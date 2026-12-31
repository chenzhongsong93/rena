//! `#153`（`RENA-DATASET-09`）`RSRB` v1（Rena SPARQL Result Binary）列式二进制结果编解码器。
//!
//! 适用媒体类型：`application/vnd.rena.sparql-results+bin`（须客户端显式请求，永不抢占 W3C 缺省 JSON）。
//!
//! ## 冻结 v1 字节文法（小端序 + 严格最短 ULEB128 + IEEE 802.3 CRC32）
//! - 通用 8 字节前缀：`b"RSRB"` + `version(1u8)` + `kind(1=Select, 2=Ask)` + `flags(0u16 LE)`
//! - `ASK`（固定 13 字节）：`prefix[0..8] || bool(0|1) || crc32(0..9)`，禁止尾随字节。
//! - `SELECT`：
//!   1. Header：`prefix[0..8] || uleb128(num_vars) || num_vars*(uleb128(len)||utf8) || header_crc32`
//!   2. 0..N 个 Row-Group：`0x01 || uleb128(group_seq) || uleb128(payload_len) || payload || crc32(group_seq_bytes || payload)`
//!      - `group_seq` 从 `0` 严格递增 `+1`；
//!      - `payload`：`uleb128(row_count >= 1) || uleb128(dict_len) || dict_strings || num_vars*(tags[row_count] + values)`，必须精确消费完；
//!      - `tag`：`0=Unbound, 1=NamedNode, 2=BlankNode, 3=PlainLiteral, 4=LangLiteral, 5=DirLangLiteral, 6=TypedLiteral, 7=TripleTerm`（`TripleTerm` 内部严禁 `0=Unbound`）。
//!   3. EOF：`0x00 || uleb128(total_groups) || uleb128(total_rows) || crc32(eof_body)`，禁止尾随字节。

use crate::exec::Bindings;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;

pub const RSRB_MAGIC: [u8; 4] = *b"RSRB";
pub const RSRB_VERSION_V1: u8 = 1;
pub const RSRB_KIND_SELECT: u8 = 1;
pub const RSRB_KIND_ASK: u8 = 2;
pub const RSRB_FRAME_ROW_GROUP: u8 = 0x01;
pub const RSRB_FRAME_EOF: u8 = 0x00;
pub const DEFAULT_ROW_GROUP_SIZE: usize = 512;

const TAG_UNBOUND: u8 = 0;
const TAG_NAMED_NODE: u8 = 1;
const TAG_BLANK_NODE: u8 = 2;
const TAG_PLAIN_LITERAL: u8 = 3;
const TAG_LANG_LITERAL: u8 = 4;
const TAG_DIR_LANG_LITERAL: u8 = 5;
const TAG_TYPED_LITERAL: u8 = 6;
const TAG_TRIPLE_TERM: u8 = 7;

const DIR_LTR: u8 = 0;
const DIR_RTL: u8 = 1;

/// `RSRB` v1 解码器分配前资源上限（防恶意输入 OOM / 字典放大 / 零变量行炸弹）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RsrbLimits {
    pub max_vars: usize,
    pub max_frame_payload_bytes: usize,
    pub max_rows_per_group: usize,
    pub max_total_rows: usize,
    pub max_dict_entries: usize,
    pub max_dict_total_bytes: usize,
    pub max_term_bytes: usize,
    pub max_triple_nesting_depth: usize,
    pub max_materialized_bytes: usize,
}

impl Default for RsrbLimits {
    fn default() -> Self {
        Self {
            max_vars: 4_096,
            max_frame_payload_bytes: 16 * 1024 * 1024,
            max_rows_per_group: 65_536,
            max_total_rows: 10_000_000,
            max_dict_entries: 262_144,
            max_dict_total_bytes: 16 * 1024 * 1024,
            max_term_bytes: 8 * 1024 * 1024,
            max_triple_nesting_depth: 32,
            max_materialized_bytes: 256 * 1024 * 1024,
        }
    }
}

/// `RSRB` v1 解码失败错误枚举（Fail-Closed）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RsrbError {
    UnexpectedEof(&'static str),
    InvalidMagic,
    UnsupportedVersion(u8),
    InvalidKind(u8),
    UnsupportedFlags(u16),
    InvalidBoolean(u8),
    InvalidFrameTag(u8),
    InvalidTermTag(u8),
    InvalidBaseDir(u8),
    NestedUnboundForbidden,
    OverlongUleb128,
    Uleb128Overflow,
    InvalidUtf8,
    CrcMismatch(&'static str),
    GroupSeqMismatch {
        expected: u64,
        got: u64,
    },
    EmptyRowGroup,
    DictIndexOutOfBounds {
        idx: usize,
        dict_len: usize,
    },
    LeftoverPayloadBytes(usize),
    EofSummaryMismatch {
        expected_groups: u64,
        got_groups: u64,
        expected_rows: u64,
        got_rows: u64,
    },
    TrailingBytes(usize),
    LimitExceeded(&'static str),
    ArithmeticOverflow(&'static str),
}

impl fmt::Display for RsrbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof(ctx) => write!(f, "RSRB unexpected EOF while reading {ctx}"),
            Self::InvalidMagic => write!(f, "RSRB invalid magic bytes"),
            Self::UnsupportedVersion(v) => write!(f, "RSRB unsupported version: {v}"),
            Self::InvalidKind(k) => write!(f, "RSRB invalid result kind: {k}"),
            Self::UnsupportedFlags(fl) => write!(f, "RSRB unsupported non-zero flags: {fl:#06x}"),
            Self::InvalidBoolean(b) => write!(f, "RSRB invalid ASK boolean byte: {b}"),
            Self::InvalidFrameTag(t) => write!(f, "RSRB invalid frame tag: {t:#04x}"),
            Self::InvalidTermTag(t) => write!(f, "RSRB invalid term tag: {t}"),
            Self::InvalidBaseDir(d) => write!(f, "RSRB invalid literal base direction: {d}"),
            Self::NestedUnboundForbidden => {
                write!(f, "RSRB Unbound(tag=0) is forbidden inside TripleTerm")
            }
            Self::OverlongUleb128 => write!(f, "RSRB non-minimal (overlong) ULEB128 encoding"),
            Self::Uleb128Overflow => write!(f, "RSRB ULEB128 exceeds u64"),
            Self::InvalidUtf8 => write!(f, "RSRB invalid UTF-8 string"),
            Self::CrcMismatch(ctx) => write!(f, "RSRB CRC32 mismatch in {ctx}"),
            Self::GroupSeqMismatch { expected, got } => {
                write!(f, "RSRB group_seq mismatch: expected {expected}, got {got}")
            }
            Self::EmptyRowGroup => write!(f, "RSRB row-group row_count must be >= 1"),
            Self::DictIndexOutOfBounds { idx, dict_len } => {
                write!(f, "RSRB string table index {idx} out of bounds (len {dict_len})")
            }
            Self::LeftoverPayloadBytes(n) => {
                write!(f, "RSRB row-group payload has {n} unconsumed trailing bytes")
            }
            Self::EofSummaryMismatch {
                expected_groups,
                got_groups,
                expected_rows,
                got_rows,
            } => write!(
                f,
                "RSRB EOF summary mismatch: expected groups={expected_groups} rows={expected_rows}, got groups={got_groups} rows={got_rows}"
            ),
            Self::TrailingBytes(n) => write!(f, "RSRB unexpected {n} trailing bytes after end"),
            Self::LimitExceeded(field) => write!(f, "RSRB safety limit exceeded: {field}"),
            Self::ArithmeticOverflow(ctx) => write!(f, "RSRB arithmetic overflow in {ctx}"),
        }
    }
}

impl std::error::Error for RsrbError {}

/// 整表解码返回类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RsrbDecoded {
    Select {
        vars: Vec<String>,
        rows: Vec<Bindings>,
    },
    Ask(bool),
}

// ---------------------------------------------------------------------------
// ULEB128 与基础字节读写工具
// ---------------------------------------------------------------------------

#[inline]
fn write_uleb128(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

#[inline]
fn read_uleb128(buf: &[u8], pos: &mut usize, ctx: &'static str) -> Result<u64, RsrbError> {
    let mut result: u64 = 0;
    let mut shift: u32 = 0;
    for i in 0..10usize {
        if *pos >= buf.len() {
            return Err(RsrbError::UnexpectedEof(ctx));
        }
        let byte = buf[*pos];
        *pos += 1;
        if i == 9 {
            if (byte & 0x80) != 0 || byte > 0x01 {
                return Err(RsrbError::Uleb128Overflow);
            }
            if byte == 0 {
                return Err(RsrbError::OverlongUleb128);
            }
            result |= ((byte & 0x01) as u64) << 63;
            return Ok(result);
        }
        let low = (byte & 0x7F) as u64;
        if (byte & 0x80) == 0 {
            if i > 0 && low == 0 {
                return Err(RsrbError::OverlongUleb128);
            }
            result |= low << shift;
            return Ok(result);
        }
        result |= low << shift;
        shift += 7;
    }
    Err(RsrbError::Uleb128Overflow)
}

#[inline]
fn read_u8(buf: &[u8], pos: &mut usize, ctx: &'static str) -> Result<u8, RsrbError> {
    if *pos >= buf.len() {
        return Err(RsrbError::UnexpectedEof(ctx));
    }
    let b = buf[*pos];
    *pos += 1;
    Ok(b)
}

#[inline]
fn read_u16_le(buf: &[u8], pos: &mut usize, ctx: &'static str) -> Result<u16, RsrbError> {
    if buf.len().saturating_sub(*pos) < 2 {
        return Err(RsrbError::UnexpectedEof(ctx));
    }
    let v = u16::from_le_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

#[inline]
fn read_u32_le(buf: &[u8], pos: &mut usize, ctx: &'static str) -> Result<u32, RsrbError> {
    if buf.len().saturating_sub(*pos) < 4 {
        return Err(RsrbError::UnexpectedEof(ctx));
    }
    let v = u32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos += 4;
    Ok(v)
}

#[inline]
fn u64_to_usize(v: u64, limit_name: &'static str) -> Result<usize, RsrbError> {
    usize::try_from(v).map_err(|_| RsrbError::LimitExceeded(limit_name))
}

// ---------------------------------------------------------------------------
// 编码器：ASK 固定 13 字节 + SELECT 分批流式 Row-Group 编码器
// ---------------------------------------------------------------------------

/// 编码 `ASK` 布尔结果为固定 13 字节 `RSRB` v1 帧。
pub fn encode_ask_bin(value: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(13);
    buf.extend_from_slice(&RSRB_MAGIC);
    buf.push(RSRB_VERSION_V1);
    buf.push(RSRB_KIND_ASK);
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.push(u8::from(value));
    let crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf
}

/// 一次性编码完整 `SELECT` 结果集为 `RSRB` v1 字节流（默认 512 行/Row-Group）。
pub fn encode_select_bin(vars: &[String], rows: &[Bindings]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = SelectBinStreamEncoder::new(vars, DEFAULT_ROW_GROUP_SIZE);
    enc.write_header(&mut out).expect("Vec write infallible");
    for chunk in rows.chunks(DEFAULT_ROW_GROUP_SIZE) {
        enc.write_batch(&mut out, chunk)
            .expect("Vec write infallible");
    }
    enc.finish(&mut out).expect("Vec write infallible");
    out
}

#[derive(Default)]
struct ChunkStringTable {
    index: HashMap<String, u32>,
    strings: Vec<String>,
}

impl ChunkStringTable {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(s.to_owned());
        self.index.insert(s.to_owned(), id);
        id
    }
}

fn term_tag(term: &Term) -> u8 {
    match term {
        Term::NamedNode(_) => TAG_NAMED_NODE,
        Term::BlankNode(_) => TAG_BLANK_NODE,
        Term::Literal(l) => match (&l.lang, &l.dir, &l.datatype) {
            (Some(_), Some(_), _) => TAG_DIR_LANG_LITERAL,
            (Some(_), None, _) => TAG_LANG_LITERAL,
            (None, _, Some(_)) => TAG_TYPED_LITERAL,
            (None, _, None) => TAG_PLAIN_LITERAL,
        },
        Term::Triple(_) => TAG_TRIPLE_TERM,
    }
}

fn encode_term_payload(term: &Term, dict: &mut ChunkStringTable, out: &mut Vec<u8>) {
    match term {
        Term::NamedNode(nn) => {
            let id = dict.intern(&nn.0);
            write_uleb128(out, id as u64);
        }
        Term::BlankNode(b) => {
            let id = dict.intern(b);
            write_uleb128(out, id as u64);
        }
        Term::Literal(l) => {
            let lex_id = dict.intern(&l.lexical);
            write_uleb128(out, lex_id as u64);
            match (&l.lang, &l.dir, &l.datatype) {
                (Some(lang), Some(dir), _) => {
                    let lang_id = dict.intern(lang);
                    write_uleb128(out, lang_id as u64);
                    out.push(match dir {
                        BaseDir::Ltr => DIR_LTR,
                        BaseDir::Rtl => DIR_RTL,
                    });
                }
                (Some(lang), None, _) => {
                    let lang_id = dict.intern(lang);
                    write_uleb128(out, lang_id as u64);
                }
                (None, _, Some(dt)) => {
                    let dt_id = dict.intern(&dt.0);
                    write_uleb128(out, dt_id as u64);
                }
                (None, _, None) => {}
            }
        }
        Term::Triple(tt) => {
            out.push(term_tag(tt.s()));
            encode_term_payload(tt.s(), dict, out);
            let p_id = dict.intern(&tt.p.0);
            write_uleb128(out, p_id as u64);
            out.push(term_tag(tt.o()));
            encode_term_payload(tt.o(), dict, out);
        }
    }
}

/// 流式分批 `RSRB` v1 `SELECT` 编码器：支持 `push_row`、`write_batch` 与零 `HashMap` 平面切片 `push_row_slice`。
pub struct SelectBinStreamEncoder {
    vars: Vec<String>,
    batch_size: usize,
    /// 按行展开的平面单元格缓冲（宽度恒等于 `self.vars.len()`，零 `BTreeMap` 分配）
    pending_cells: Vec<Option<Term>>,
    pending_rows: usize,
    group_seq: u64,
    total_rows: u64,
    header_written: bool,
    finished: bool,
}

impl SelectBinStreamEncoder {
    pub fn new(vars: &[String], batch_size: usize) -> Self {
        let batch_size = batch_size.max(1);
        let cap_rows = batch_size.min(DEFAULT_ROW_GROUP_SIZE);
        Self {
            vars: vars.to_vec(),
            batch_size,
            pending_cells: Vec::with_capacity(cap_rows.saturating_mul(vars.len())),
            pending_rows: 0,
            group_seq: 0,
            total_rows: 0,
            header_written: false,
            finished: false,
        }
    }

    pub fn write_header(&mut self, w: &mut dyn Write) -> io::Result<()> {
        if self.header_written {
            return Ok(());
        }
        let mut hdr = Vec::with_capacity(16 + self.vars.len() * 8);
        hdr.extend_from_slice(&RSRB_MAGIC);
        hdr.push(RSRB_VERSION_V1);
        hdr.push(RSRB_KIND_SELECT);
        hdr.extend_from_slice(&0u16.to_le_bytes());
        write_uleb128(&mut hdr, self.vars.len() as u64);
        for v in &self.vars {
            write_uleb128(&mut hdr, v.len() as u64);
            hdr.extend_from_slice(v.as_bytes());
        }
        let crc = crc32fast::hash(&hdr);
        hdr.extend_from_slice(&crc.to_le_bytes());
        w.write_all(&hdr)?;
        self.header_written = true;
        Ok(())
    }

    pub fn push_row(&mut self, w: &mut dyn Write, row: &Bindings) -> io::Result<()> {
        if !self.header_written {
            self.write_header(w)?;
        }
        for var in &self.vars {
            self.pending_cells.push(row.get(var).cloned());
        }
        self.pending_rows += 1;
        if self.pending_rows >= self.batch_size {
            self.flush_pending(w)?;
        }
        Ok(())
    }

    /// Issue `#147`: 直接推入按 `self.vars` 对齐的一行切片（零 `BTreeMap` 查找与每行堆映射）
    pub fn push_row_slice(&mut self, w: &mut dyn Write, vals: &[Option<Term>]) -> io::Result<()> {
        if !self.header_written {
            self.write_header(w)?;
        }
        for col in 0..self.vars.len() {
            self.pending_cells
                .push(vals.get(col).and_then(Option::as_ref).cloned());
        }
        self.pending_rows += 1;
        if self.pending_rows >= self.batch_size {
            self.flush_pending(w)?;
        }
        Ok(())
    }

    /// 直接推入一批已物化行切片（空切片忽略；超过 `batch_size` 时自动按 `batch_size` 切片）。
    pub fn write_batch(&mut self, w: &mut dyn Write, rows: &[Bindings]) -> io::Result<()> {
        if !self.header_written {
            self.write_header(w)?;
        }
        self.flush_pending(w)?;
        for chunk in rows.chunks(self.batch_size) {
            if !chunk.is_empty() {
                for row in chunk {
                    for var in &self.vars {
                        self.pending_cells.push(row.get(var).cloned());
                    }
                    self.pending_rows += 1;
                }
                self.flush_pending(w)?;
            }
        }
        Ok(())
    }

    pub fn finish(&mut self, w: &mut dyn Write) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        if !self.header_written {
            self.write_header(w)?;
        }
        self.flush_pending(w)?;
        let mut eof = Vec::with_capacity(24);
        eof.push(RSRB_FRAME_EOF);
        write_uleb128(&mut eof, self.group_seq);
        write_uleb128(&mut eof, self.total_rows);
        let crc = crc32fast::hash(&eof);
        eof.extend_from_slice(&crc.to_le_bytes());
        w.write_all(&eof)?;
        self.finished = true;
        Ok(())
    }

    fn flush_pending(&mut self, w: &mut dyn Write) -> io::Result<()> {
        if self.pending_rows == 0 {
            return Ok(());
        }
        let row_count = self.pending_rows;
        self.pending_rows = 0;
        let cells = std::mem::take(&mut self.pending_cells);
        self.emit_row_group_from_cells(w, row_count, &cells)?;
        let mut reused = cells;
        reused.clear();
        self.pending_cells = reused;
        Ok(())
    }

    fn emit_row_group_from_cells(
        &mut self,
        w: &mut dyn Write,
        row_count: usize,
        cells: &[Option<Term>],
    ) -> io::Result<()> {
        debug_assert!(row_count > 0);
        let ncols = self.vars.len();
        debug_assert_eq!(cells.len(), row_count * ncols);
        let mut dict = ChunkStringTable::default();
        let mut col_buf = Vec::with_capacity(row_count * ncols.max(1) * 3);

        for col in 0..ncols {
            // 1. 紧凑 row_count 字节 tags 数组
            for r in 0..row_count {
                let tag = match &cells[r * ncols + col] {
                    Some(t) => term_tag(t),
                    None => TAG_UNBOUND,
                };
                col_buf.push(tag);
            }
            // 2. 仅针对非 Unbound 槽位紧随紧凑列载荷
            for r in 0..row_count {
                if let Some(t) = &cells[r * ncols + col] {
                    encode_term_payload(t, &mut dict, &mut col_buf);
                }
            }
        }

        // 组装完整 payload = row_count || dict_len || dict_strings || col_buf
        let mut payload = Vec::with_capacity(16 + dict.strings.len() * 16 + col_buf.len());
        write_uleb128(&mut payload, row_count as u64);
        write_uleb128(&mut payload, dict.strings.len() as u64);
        for s in &dict.strings {
            write_uleb128(&mut payload, s.len() as u64);
            payload.extend_from_slice(s.as_bytes());
        }
        payload.extend_from_slice(&col_buf);

        let mut seq_bytes = Vec::with_capacity(10);
        write_uleb128(&mut seq_bytes, self.group_seq);

        let mut frame_hdr = Vec::with_capacity(1 + seq_bytes.len() + 10);
        frame_hdr.push(RSRB_FRAME_ROW_GROUP);
        frame_hdr.extend_from_slice(&seq_bytes);
        write_uleb128(&mut frame_hdr, payload.len() as u64);

        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&seq_bytes);
        hasher.update(&payload);
        let crc = hasher.finalize();

        w.write_all(&frame_hdr)?;
        w.write_all(&payload)?;
        w.write_all(&crc.to_le_bytes())?;

        self.group_seq += 1;
        self.total_rows += row_count as u64;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 解码器：恒定内存按批流式 RsrbStreamDecoder + 整表物化 decode_bin_with_limits
// ---------------------------------------------------------------------------

fn dict_lookup(dict: &[String], idx_u64: u64) -> Result<&str, RsrbError> {
    let idx = usize::try_from(idx_u64).map_err(|_| RsrbError::DictIndexOutOfBounds {
        idx: usize::MAX,
        dict_len: dict.len(),
    })?;
    dict.get(idx)
        .map(String::as_str)
        .ok_or(RsrbError::DictIndexOutOfBounds {
            idx,
            dict_len: dict.len(),
        })
}

fn decode_term_payload(
    tag: u8,
    payload: &[u8],
    pos: &mut usize,
    dict: &[String],
    depth: usize,
    limits: &RsrbLimits,
) -> Result<Term, RsrbError> {
    match tag {
        TAG_NAMED_NODE => {
            let id = read_uleb128(payload, pos, "named_node_id")?;
            Ok(Term::NamedNode(NamedNode::new(dict_lookup(dict, id)?)))
        }
        TAG_BLANK_NODE => {
            let id = read_uleb128(payload, pos, "blank_node_id")?;
            Ok(Term::BlankNode(dict_lookup(dict, id)?.to_owned()))
        }
        TAG_PLAIN_LITERAL => {
            let lex_id = read_uleb128(payload, pos, "plain_lit_lex")?;
            Ok(Term::Literal(Literal {
                lexical: dict_lookup(dict, lex_id)?.to_owned(),
                datatype: None,
                lang: None,
                dir: None,
            }))
        }
        TAG_LANG_LITERAL => {
            let lex_id = read_uleb128(payload, pos, "lang_lit_lex")?;
            let lang_id = read_uleb128(payload, pos, "lang_lit_lang")?;
            Ok(Term::Literal(Literal {
                lexical: dict_lookup(dict, lex_id)?.to_owned(),
                datatype: None,
                lang: Some(dict_lookup(dict, lang_id)?.to_owned()),
                dir: None,
            }))
        }
        TAG_DIR_LANG_LITERAL => {
            let lex_id = read_uleb128(payload, pos, "dir_lit_lex")?;
            let lang_id = read_uleb128(payload, pos, "dir_lit_lang")?;
            let dir_b = read_u8(payload, pos, "dir_lit_dir")?;
            let dir = match dir_b {
                DIR_LTR => BaseDir::Ltr,
                DIR_RTL => BaseDir::Rtl,
                other => return Err(RsrbError::InvalidBaseDir(other)),
            };
            Ok(Term::Literal(Literal {
                lexical: dict_lookup(dict, lex_id)?.to_owned(),
                datatype: None,
                lang: Some(dict_lookup(dict, lang_id)?.to_owned()),
                dir: Some(dir),
            }))
        }
        TAG_TYPED_LITERAL => {
            let lex_id = read_uleb128(payload, pos, "typed_lit_lex")?;
            let dt_id = read_uleb128(payload, pos, "typed_lit_dt")?;
            Ok(Term::Literal(Literal {
                lexical: dict_lookup(dict, lex_id)?.to_owned(),
                datatype: Some(NamedNode::new(dict_lookup(dict, dt_id)?)),
                lang: None,
                dir: None,
            }))
        }
        TAG_TRIPLE_TERM => {
            let next_depth = depth
                .checked_add(1)
                .ok_or(RsrbError::ArithmeticOverflow("triple_nesting_depth"))?;
            if next_depth > limits.max_triple_nesting_depth {
                return Err(RsrbError::LimitExceeded("max_triple_nesting_depth"));
            }
            let s_tag = read_u8(payload, pos, "triple_s_tag")?;
            if s_tag == TAG_UNBOUND {
                return Err(RsrbError::NestedUnboundForbidden);
            }
            let s = decode_term_payload(s_tag, payload, pos, dict, next_depth, limits)?;
            let p_id = read_uleb128(payload, pos, "triple_p_id")?;
            let p = NamedNode::new(dict_lookup(dict, p_id)?);
            let o_tag = read_u8(payload, pos, "triple_o_tag")?;
            if o_tag == TAG_UNBOUND {
                return Err(RsrbError::NestedUnboundForbidden);
            }
            let o = decode_term_payload(o_tag, payload, pos, dict, next_depth, limits)?;
            Ok(Term::Triple(Arc::new(TripleTerm::new(s, p, o))))
        }
        other => Err(RsrbError::InvalidTermTag(other)),
    }
}

/// 按 Row-Group 批次流式解码 `RSRB` v1 `SELECT` 载荷（恒定内存消费，严格前置 `RsrbLimits` 与 CRC32 校验）。
pub struct RsrbStreamDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
    limits: RsrbLimits,
    vars: Vec<String>,
    expected_seq: u64,
    total_rows: u64,
    eof_reached: bool,
}

impl<'a> RsrbStreamDecoder<'a> {
    pub fn new(buf: &'a [u8], limits: RsrbLimits) -> Result<Self, RsrbError> {
        if buf.len() < 8 {
            return Err(RsrbError::UnexpectedEof("prefix"));
        }
        if buf[0..4] != RSRB_MAGIC {
            return Err(RsrbError::InvalidMagic);
        }
        if buf[4] != RSRB_VERSION_V1 {
            return Err(RsrbError::UnsupportedVersion(buf[4]));
        }
        if buf[5] != RSRB_KIND_SELECT {
            return Err(RsrbError::InvalidKind(buf[5]));
        }
        let mut pos = 6usize;
        let flags = read_u16_le(buf, &mut pos, "flags")?;
        if flags != 0 {
            return Err(RsrbError::UnsupportedFlags(flags));
        }
        let num_vars = u64_to_usize(read_uleb128(buf, &mut pos, "num_vars")?, "max_vars")?;
        if num_vars > limits.max_vars {
            return Err(RsrbError::LimitExceeded("max_vars"));
        }
        let cap = num_vars.min(buf.len().saturating_sub(pos)).min(4_096);
        let mut vars = Vec::with_capacity(cap);
        for _ in 0..num_vars {
            let vlen = u64_to_usize(read_uleb128(buf, &mut pos, "var_len")?, "max_term_bytes")?;
            if vlen > limits.max_term_bytes {
                return Err(RsrbError::LimitExceeded("max_term_bytes"));
            }
            if buf.len().saturating_sub(pos) < vlen {
                return Err(RsrbError::UnexpectedEof("var_name"));
            }
            let s =
                std::str::from_utf8(&buf[pos..pos + vlen]).map_err(|_| RsrbError::InvalidUtf8)?;
            vars.push(s.to_owned());
            pos += vlen;
        }
        let header_end = pos;
        let expected_crc = read_u32_le(buf, &mut pos, "header_crc32")?;
        let actual_crc = crc32fast::hash(&buf[0..header_end]);
        if expected_crc != actual_crc {
            return Err(RsrbError::CrcMismatch("header"));
        }
        Ok(Self {
            buf,
            pos,
            limits,
            vars,
            expected_seq: 0,
            total_rows: 0,
            eof_reached: false,
        })
    }

    pub fn vars(&self) -> &[String] {
        &self.vars
    }

    /// 读取并验证下一批 Row-Group；遇到合法 EOF 帧且无尾随字节时返回 `Ok(None)`。
    pub fn next_batch(&mut self) -> Result<Option<Vec<Bindings>>, RsrbError> {
        if self.eof_reached {
            return Ok(None);
        }
        let frame_tag = read_u8(self.buf, &mut self.pos, "frame_tag")?;
        match frame_tag {
            RSRB_FRAME_EOF => {
                let eof_start = self.pos - 1;
                let eof_groups = read_uleb128(self.buf, &mut self.pos, "eof_total_groups")?;
                let eof_rows = read_uleb128(self.buf, &mut self.pos, "eof_total_rows")?;
                let eof_end = self.pos;
                let expected_crc = read_u32_le(self.buf, &mut self.pos, "eof_crc32")?;
                let actual_crc = crc32fast::hash(&self.buf[eof_start..eof_end]);
                if expected_crc != actual_crc {
                    return Err(RsrbError::CrcMismatch("eof"));
                }
                if eof_groups != self.expected_seq || eof_rows != self.total_rows {
                    return Err(RsrbError::EofSummaryMismatch {
                        expected_groups: self.expected_seq,
                        got_groups: eof_groups,
                        expected_rows: self.total_rows,
                        got_rows: eof_rows,
                    });
                }
                let rem = self.buf.len().saturating_sub(self.pos);
                if rem > 0 {
                    return Err(RsrbError::TrailingBytes(rem));
                }
                self.eof_reached = true;
                Ok(None)
            }
            RSRB_FRAME_ROW_GROUP => {
                let seq_start = self.pos;
                let group_seq = read_uleb128(self.buf, &mut self.pos, "group_seq")?;
                let seq_bytes = &self.buf[seq_start..self.pos];
                if group_seq != self.expected_seq {
                    return Err(RsrbError::GroupSeqMismatch {
                        expected: self.expected_seq,
                        got: group_seq,
                    });
                }
                let payload_len = u64_to_usize(
                    read_uleb128(self.buf, &mut self.pos, "payload_len")?,
                    "max_frame_payload_bytes",
                )?;
                if payload_len > self.limits.max_frame_payload_bytes {
                    return Err(RsrbError::LimitExceeded("max_frame_payload_bytes"));
                }
                if self.buf.len().saturating_sub(self.pos) < payload_len.saturating_add(4) {
                    return Err(RsrbError::UnexpectedEof("row_group_payload"));
                }
                let payload = &self.buf[self.pos..self.pos + payload_len];
                self.pos += payload_len;
                let expected_crc = read_u32_le(self.buf, &mut self.pos, "frame_crc32")?;
                let mut hasher = crc32fast::Hasher::new();
                hasher.update(seq_bytes);
                hasher.update(payload);
                if expected_crc != hasher.finalize() {
                    return Err(RsrbError::CrcMismatch("row_group"));
                }

                let rows = self.decode_row_group_payload(payload)?;
                self.expected_seq = self
                    .expected_seq
                    .checked_add(1)
                    .ok_or(RsrbError::ArithmeticOverflow("group_seq"))?;
                Ok(Some(rows))
            }
            other => Err(RsrbError::InvalidFrameTag(other)),
        }
    }

    fn decode_row_group_payload(&mut self, payload: &[u8]) -> Result<Vec<Bindings>, RsrbError> {
        let mut ppos = 0usize;
        let row_count = u64_to_usize(
            read_uleb128(payload, &mut ppos, "row_count")?,
            "max_rows_per_group",
        )?;
        if row_count == 0 {
            return Err(RsrbError::EmptyRowGroup);
        }
        if row_count > self.limits.max_rows_per_group {
            return Err(RsrbError::LimitExceeded("max_rows_per_group"));
        }
        let next_total = self
            .total_rows
            .checked_add(row_count as u64)
            .ok_or(RsrbError::ArithmeticOverflow("total_rows"))?;
        if next_total > self.limits.max_total_rows as u64 {
            return Err(RsrbError::LimitExceeded("max_total_rows"));
        }

        // 校验每列 tags 至少需要 row_count 字节（零变量时允许 0）
        let min_tag_bytes = row_count
            .checked_mul(self.vars.len())
            .ok_or(RsrbError::ArithmeticOverflow("tag_matrix_bytes"))?;
        if payload.len().saturating_sub(ppos) < min_tag_bytes {
            return Err(RsrbError::UnexpectedEof("column_tags"));
        }

        // Chunk-local String Table（先检上限再分配）
        let dict_len = u64_to_usize(
            read_uleb128(payload, &mut ppos, "dict_len")?,
            "max_dict_entries",
        )?;
        if dict_len > self.limits.max_dict_entries {
            return Err(RsrbError::LimitExceeded("max_dict_entries"));
        }
        let dict_cap = dict_len.min(payload.len().saturating_sub(ppos)).min(65_536);
        let mut dict = Vec::with_capacity(dict_cap);
        let mut dict_total_bytes: usize = 0;
        for _ in 0..dict_len {
            let slen = u64_to_usize(
                read_uleb128(payload, &mut ppos, "dict_str_len")?,
                "max_term_bytes",
            )?;
            if slen > self.limits.max_term_bytes {
                return Err(RsrbError::LimitExceeded("max_term_bytes"));
            }
            dict_total_bytes = dict_total_bytes
                .checked_add(slen)
                .ok_or(RsrbError::ArithmeticOverflow("dict_total_bytes"))?;
            if dict_total_bytes > self.limits.max_dict_total_bytes {
                return Err(RsrbError::LimitExceeded("max_dict_total_bytes"));
            }
            if payload.len().saturating_sub(ppos) < slen {
                return Err(RsrbError::UnexpectedEof("dict_str_bytes"));
            }
            let s = std::str::from_utf8(&payload[ppos..ppos + slen])
                .map_err(|_| RsrbError::InvalidUtf8)?;
            dict.push(s.to_owned());
            ppos += slen;
        }

        // 已按 max_rows_per_group 与剩余字节完成前置校验，安全分配本批行
        let mut rows: Vec<Bindings> = (0..row_count).map(|_| Bindings::new()).collect();
        for var in &self.vars {
            if payload.len().saturating_sub(ppos) < row_count {
                return Err(RsrbError::UnexpectedEof("col_tags"));
            }
            let tags = &payload[ppos..ppos + row_count];
            ppos += row_count;
            for (r_idx, &tag) in tags.iter().enumerate() {
                if tag == TAG_UNBOUND {
                    continue;
                }
                let term = decode_term_payload(tag, payload, &mut ppos, &dict, 0, &self.limits)?;
                rows[r_idx].insert(var.clone(), term);
            }
        }

        let leftover = payload.len().saturating_sub(ppos);
        if leftover > 0 {
            return Err(RsrbError::LeftoverPayloadBytes(leftover));
        }

        self.total_rows = next_total;
        Ok(rows)
    }
}

fn estimate_term_bytes(term: &Term) -> Option<usize> {
    match term {
        Term::NamedNode(nn) => nn.0.len().checked_add(32),
        Term::BlankNode(b) => b.len().checked_add(32),
        Term::Literal(l) => l
            .lexical
            .len()
            .checked_add(l.datatype.as_ref().map_or(0, |d| d.0.len()))?
            .checked_add(l.lang.as_ref().map_or(0, String::len))?
            .checked_add(64),
        Term::Triple(tt) => estimate_term_bytes(tt.s())?
            .checked_add(tt.p.0.len())?
            .checked_add(estimate_term_bytes(tt.o())?)?
            .checked_add(64),
    }
}

fn estimate_batch_materialized_bytes(batch: &[Bindings], num_vars: usize) -> Option<usize> {
    let base_per_row = num_vars.max(1).checked_mul(32)?;
    let mut total: usize = 0;
    for row in batch {
        total = total.checked_add(base_per_row)?;
        for (k, v) in row {
            total = total
                .checked_add(k.len())?
                .checked_add(estimate_term_bytes(v)?)?;
        }
    }
    Some(total)
}

/// 按指定 `RsrbLimits` 解码完整 `RSRB` v1 响应（自动识别 `SELECT` 或 `ASK`）。
pub fn decode_bin_with_limits(buf: &[u8], limits: RsrbLimits) -> Result<RsrbDecoded, RsrbError> {
    if buf.len() < 8 {
        return Err(RsrbError::UnexpectedEof("prefix"));
    }
    if buf[0..4] != RSRB_MAGIC {
        return Err(RsrbError::InvalidMagic);
    }
    if buf[4] != RSRB_VERSION_V1 {
        return Err(RsrbError::UnsupportedVersion(buf[4]));
    }
    match buf[5] {
        RSRB_KIND_ASK => {
            if buf.len() < 13 {
                return Err(RsrbError::UnexpectedEof("ask_frame"));
            }
            if buf.len() > 13 {
                return Err(RsrbError::TrailingBytes(buf.len() - 13));
            }
            let flags = u16::from_le_bytes([buf[6], buf[7]]);
            if flags != 0 {
                return Err(RsrbError::UnsupportedFlags(flags));
            }
            let expected_crc = u32::from_le_bytes([buf[9], buf[10], buf[11], buf[12]]);
            let actual_crc = crc32fast::hash(&buf[0..9]);
            if expected_crc != actual_crc {
                return Err(RsrbError::CrcMismatch("ask"));
            }
            let val = match buf[8] {
                0 => false,
                1 => true,
                other => return Err(RsrbError::InvalidBoolean(other)),
            };
            Ok(RsrbDecoded::Ask(val))
        }
        RSRB_KIND_SELECT => {
            let mut dec = RsrbStreamDecoder::new(buf, limits.clone())?;
            let vars = dec.vars().to_vec();
            let mut all_rows = Vec::new();
            let mut mat_bytes: usize = 0;
            while let Some(batch) = dec.next_batch()? {
                let batch_bytes = estimate_batch_materialized_bytes(&batch, vars.len())
                    .ok_or(RsrbError::ArithmeticOverflow("materialized_bytes"))?;
                mat_bytes = mat_bytes
                    .checked_add(batch_bytes)
                    .ok_or(RsrbError::ArithmeticOverflow("materialized_bytes"))?;
                if mat_bytes > limits.max_materialized_bytes {
                    return Err(RsrbError::LimitExceeded("max_materialized_bytes"));
                }
                all_rows.extend(batch);
            }
            Ok(RsrbDecoded::Select {
                vars,
                rows: all_rows,
            })
        }
        other => Err(RsrbError::InvalidKind(other)),
    }
}

/// 按默认安全上限解码完整 `RSRB` v1 响应。
pub fn decode_bin(buf: &[u8]) -> Result<RsrbDecoded, RsrbError> {
    decode_bin_with_limits(buf, RsrbLimits::default())
}
