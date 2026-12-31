//! HDT v1（Binary RDF）装载器（批 CE / ADR-CE1 P3 #10）
//!
//! 支持面 = HDT v1 主流形态（R4 裁决：规范碎片化，非主流变体 fail-closed）：
//! - 全局/头/字典/三元组四段 ControlInformation（cookie `$HDT` + type 字节 +
//!   `<format>\0` + `k=v;...\0` + CRC16/ARC〔poly 0x8005 reflected, init/xorout 0〕）
//! - 字典 = FourSectionDictionary 布局（`#dictionaryFour` / `#dictionaryLiteral`
//!   两标签同构），四段顺序 shared/subjects/predicates/objects，每段 PFC
//!   （CSD_PFC type=2：type + VByte(numstrings,bytes,blocksize) + CRC8 段头 +
//!   LogSequence2 块指针 + 打包文本 + CRC32C——块内首串全量 + NUL，
//!   其余 VByte 公共前缀长 + 后缀 + NUL）
//! - 三元组 = BitmapTriples（`#triplesBitmap`，控件属性 order=1 即 SPO，
//!   其余控件序 fail-closed——"Y ordered" 断言）：BitSequence375 plain
//!   位图（type=1，LSB-first）×2 + LogSequence2 整数流（type=1，定宽位打包
//!   LSB-first）×2；其余序列编码（Int32 ArraySequence 无类型字节/CRC、
//!   Huffman/Wavelet）fail-closed
//! - CRC：CRC8/SMBUS（poly 0x07，init/xorout 0，非反射）段头；CRC32C
//!   （Castagnoli poly 0x1EDC6F41 reflected，init/xorout 0xFFFFFFFF）数据；
//!   CRC16 仅护 ControlInformation（header 数据段无 CRC——hdt-cpp
//!   PlainHeader 实证）
//!
//! 字典串 → Term 口径（hdt-java/pyHDT 实证）：IRI 裸串无 `<>`；
//! `_:label` bnode（装载即会话重标签，批 T ADR-T5 同口径）；`"..."` 字面量
//! 宽松切分——后缀优先（末位 `"^^<dt>` / `"@lang`），值区 NT 转义展开，
//! 未知转义/裸控制字符原样保留（lenient 臂，HDT 字典串非严格 NT 词法——
//! 官方样本 pyhdt-test.hdt 含裸 CR/LF/未转义引号实例）。
//!
//! fail-closed 变体（明确错误，不静默）：HDT v2 cookie、Plain/Hash/HTFC 字典、
//! FM-Index 对象段（hdt-cpp LiteralDictionary 缺省，literals.hdt 反例锁）、
//! QuadTriples/triplesList、非 SPO 控件序、CRC 校验失败、截断/越界。

use super::RdfParser;
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Quad, Term};
use std::collections::HashMap;

pub struct HdtParser;

impl RdfParser for HdtParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        match parse_document(reader) {
            Ok(quads) => Box::new(quads.into_iter().map(Ok)),
            // 文档级错误产出单个错误 Item（二进制格式遇错无法安全续传，部分产出丢弃——
            // rdfxml 同型先例）
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }

    fn format(&self) -> super::RdfFormat {
        super::RdfFormat::Hdt
    }
}

// ---------- CRC（手滚，多项式以 hdt-cpp 参考实现为准） ----------

/// CRC-8/SMBUS：poly 0x07，init 0x00，非反射，xorout 0x00
fn crc8(buf: &[u8]) -> u8 {
    let mut crc: u8 = 0;
    for &b in buf {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-16/ARC：poly 0x8005 reflected（即右移 0xA001），init/xorout 0x0000，小端落盘
fn crc16(buf: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in buf {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// CRC-32C（Castagnoli）：poly 0x1EDC6F41 reflected（右移 0x82F63B78），
/// init/xorout 0xFFFFFFFF，小端落盘
fn crc32c(buf: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in buf {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    crc ^ 0xFFFF_FFFF
}

// ---------- 字节游标（全程越界 fail-closed） ----------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn err(&self, kind: impl Into<String>) -> RdfError {
        RdfError::Parse {
            line: 0,
            col: self.pos,
            kind: kind.into(),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], RdfError> {
        if self.buf.len() - self.pos < n {
            return Err(self.err(format!("HDT 截断：需 {n} 字节")));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, RdfError> {
        Ok(self.take(1)?[0])
    }

    fn u16_le(&mut self) -> Result<u16, RdfError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32_le(&mut self) -> Result<u32, RdfError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// NUL 结尾 UTF-8 串
    fn cstr(&mut self) -> Result<String, RdfError> {
        let Some(rel) = self.buf[self.pos..].iter().position(|&b| b == 0) else {
            return Err(self.err("HDT 截断：NUL 结尾串未闭合"));
        };
        let raw = &self.buf[self.pos..self.pos + rel];
        self.pos += rel + 1;
        String::from_utf8(raw.to_vec()).map_err(|_| self.err("HDT 非 UTF-8 串"))
    }

    /// VByte：7 位小端组，终止字节高位置位（hdt-cpp libdcs VByte 语义）
    fn vbyte(&mut self) -> Result<u64, RdfError> {
        let mut v: u64 = 0;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            if shift >= 64 {
                return Err(self.err("HDT VByte 超 64 位"));
            }
            v |= ((b & 0x7F) as u64) << shift;
            shift += 7;
            if b & 0x80 != 0 {
                return Ok(v);
            }
        }
    }
}

// ---------- ControlInformation ----------

const CI_GLOBAL: u8 = 1;
const CI_HEADER: u8 = 2;
const CI_DICTIONARY: u8 = 3;
const CI_TRIPLES: u8 = 4;

struct ControlInfo {
    format: String,
    props: HashMap<String, String>,
}

fn read_control_info(r: &mut Reader, expect_type: u8, name: &str) -> Result<ControlInfo, RdfError> {
    let start = r.pos;
    if r.take(4)? != b"$HDT" {
        return Err(r.err(format!("HDT {name}：cookie 非 $HDT")));
    }
    let t = r.u8()?;
    if t != expect_type {
        return Err(r.err(format!("HDT {name}：段类型 {t} 非预期 {expect_type}")));
    }
    let format = r.cstr()?;
    let props_raw = r.cstr()?;
    let body_end = r.pos;
    let stored = r.u16_le()?;
    let calc = crc16(&r.buf[start..body_end]);
    if stored != calc {
        return Err(r.err(format!(
            "HDT {name}：ControlInformation CRC16 校验失败（存 {stored:#06x} 算 {calc:#06x}）"
        )));
    }
    let mut props = HashMap::new();
    for kv in props_raw.split(';') {
        if kv.is_empty() {
            continue;
        }
        if let Some((k, v)) = kv.split_once('=') {
            props.insert(k.to_string(), v.to_string());
        }
    }
    Ok(ControlInfo { format, props })
}

// ---------- 位图 / 整数序列 ----------

/// BitSequence375 plain（type=1）：type + VByte(numbits) + CRC8 + 位数据 + CRC32C。
/// 位序 LSB-first（hdt-cpp bitget：bit p = word[p/64] >> (p%64)）。
struct Bitmap {
    nbits: u64,
    data: Vec<u8>,
}

impl Bitmap {
    fn access(&self, i: u64) -> bool {
        (self.data[(i / 8) as usize] >> (i % 8)) & 1 == 1
    }
}

fn read_bitmap(r: &mut Reader, name: &str) -> Result<Bitmap, RdfError> {
    let start = r.pos;
    let t = r.u8()?;
    if t != 1 {
        return Err(r.err(format!(
            "HDT {name}：位图编码 type={t} 非 plain(1)（RRR 等变体不支持）"
        )));
    }
    let nbits = r.vbyte()?;
    let hdr_end = r.pos;
    if r.u8()? != crc8(&r.buf[start..hdr_end]) {
        return Err(r.err(format!("HDT {name}：位图头 CRC8 校验失败")));
    }
    let nbytes = nbits.div_ceil(8);
    if nbytes > (r.buf.len() - r.pos) as u64 {
        return Err(r.err(format!("HDT {name}：位图数据越界")));
    }
    let data = r.take(nbytes as usize)?.to_vec();
    let stored = r.u32_le()?;
    if stored != crc32c(&data) {
        return Err(r.err(format!("HDT {name}：位图数据 CRC32C 校验失败")));
    }
    Ok(Bitmap { nbits, data })
}

/// LogSequence2（type=1）：type + numbits + VByte(numentries) + CRC8 +
/// 定宽位打包数据（LSB-first）+ CRC32C。其余整数序列编码 fail-closed
/// （Int32 ArraySequence 无类型字节/CRC，Huffman/Wavelet 非生成面）。
fn read_int_sequence(r: &mut Reader, name: &str) -> Result<Vec<u64>, RdfError> {
    let start = r.pos;
    let t = r.u8()?;
    if t != 1 {
        return Err(r.err(format!(
            "HDT {name}：整数序列编码 type={t} 非 LogSequence2(1)"
        )));
    }
    let numbits = r.u8()? as u64;
    if numbits > 64 {
        return Err(r.err(format!("HDT {name}：LogSequence2 numbits={numbits} 超 64")));
    }
    let n = r.vbyte()?;
    let hdr_end = r.pos;
    if r.u8()? != crc8(&r.buf[start..hdr_end]) {
        return Err(r.err(format!("HDT {name}：序列头 CRC8 校验失败")));
    }
    let nbytes = numbits.checked_mul(n).map(|b| b.div_ceil(8));
    let Some(nbytes) = nbytes else {
        return Err(r.err(format!("HDT {name}：序列尺寸溢出")));
    };
    if nbytes > (r.buf.len() - r.pos) as u64 {
        return Err(r.err(format!("HDT {name}：序列数据越界")));
    }
    let raw = r.take(nbytes as usize)?.to_vec();
    let stored = r.u32_le()?;
    if stored != crc32c(&raw) {
        return Err(r.err(format!("HDT {name}：序列数据 CRC32C 校验失败")));
    }
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let mut v: u64 = 0;
        for k in 0..numbits {
            let bitpos = i * numbits + k;
            let bit = (raw[(bitpos / 8) as usize] >> (bitpos % 8)) & 1;
            v |= (bit as u64) << k;
        }
        out.push(v);
    }
    Ok(out)
}

// ---------- PFC 字典段 ----------

/// CSD_PFC（type=2）：type + VByte(numstrings,bytes,blocksize) + CRC8 +
/// LogSequence2 块指针 + `bytes` 字节打包文本 + CRC32C。
/// 文本布局：每块首串全量 + NUL；块内其余 = VByte(公共前缀长) + 后缀 + NUL。
fn read_pfc_section(r: &mut Reader, name: &str) -> Result<Vec<String>, RdfError> {
    let start = r.pos;
    let t = r.u8()?;
    if t != 2 {
        return Err(r.err(format!(
            "HDT 字典段 {name}：CSD type={t} 非 PFC(2)（Plain/FM-Index/HTFC 等变体 fail-closed）"
        )));
    }
    let numstrings = r.vbyte()?;
    let nbytes = r.vbyte()?;
    let blocksize = r.vbyte()?;
    let hdr_end = r.pos;
    if r.u8()? != crc8(&r.buf[start..hdr_end]) {
        return Err(r.err(format!("HDT 字典段 {name}：段头 CRC8 校验失败")));
    }
    if numstrings > 0 && blocksize == 0 {
        return Err(r.err(format!("HDT 字典段 {name}：blocksize=0 非法")));
    }
    // 每条串至少占 1 字节 NUL——早于分配的规模护栏
    if numstrings > nbytes {
        return Err(r.err(format!(
            "HDT 字典段 {name}：numstrings={numstrings} > bytes={nbytes} 不一致"
        )));
    }
    // 块指针序列（须消费 + 校验；顺序解码不依赖其值，仅做一致性断言）
    let pointers = read_int_sequence(r, name)?;
    if numstrings > 0 {
        let expect_blocks = numstrings.div_ceil(blocksize);
        if pointers.len() as u64 != expect_blocks + 1 {
            return Err(r.err(format!(
                "HDT 字典段 {name}：块指针数 {} 与 numstrings/blocksize 不一致",
                pointers.len()
            )));
        }
    }
    if nbytes > (r.buf.len() - r.pos) as u64 {
        return Err(r.err(format!("HDT 字典段 {name}：文本越界")));
    }
    let text = r.take(nbytes as usize)?.to_vec();
    let stored = r.u32_le()?;
    if stored != crc32c(&text) {
        return Err(r.err(format!("HDT 字典段 {name}：文本 CRC32C 校验失败")));
    }
    // 顺序解码（块界 = 每 blocksize 条，无需指针寻址）
    let mut out: Vec<String> = Vec::with_capacity(numstrings as usize);
    let mut pos = 0usize;
    let mut prev = String::new();
    for i in 0..numstrings {
        let in_block = i % blocksize;
        let s = if in_block == 0 {
            let Some(rel) = text[pos..].iter().position(|&b| b == 0) else {
                return Err(r.err(format!("HDT 字典段 {name}：串 #{i} 未闭合")));
            };
            let raw = &text[pos..pos + rel];
            pos += rel + 1;
            String::from_utf8(raw.to_vec())
                .map_err(|_| r.err(format!("HDT 字典段 {name}：串 #{i} 非 UTF-8")))?
        } else {
            // 块内 VByte 公共前缀长
            let mut prefix: u64 = 0;
            let mut shift = 0u32;
            loop {
                if pos >= text.len() {
                    return Err(r.err(format!("HDT 字典段 {name}：串 #{i} 前缀越界")));
                }
                let b = text[pos];
                pos += 1;
                prefix |= ((b & 0x7F) as u64) << shift;
                shift += 7;
                if b & 0x80 != 0 {
                    break;
                }
            }
            if prefix as usize > prev.len() || !prev.is_char_boundary(prefix as usize) {
                return Err(r.err(format!(
                    "HDT 字典段 {name}：串 #{i} 公共前缀长 {prefix} 越界"
                )));
            }
            let Some(rel) = text[pos..].iter().position(|&b| b == 0) else {
                return Err(r.err(format!("HDT 字典段 {name}：串 #{i} 后缀未闭合")));
            };
            let suf = &text[pos..pos + rel];
            pos += rel + 1;
            let suf = String::from_utf8(suf.to_vec())
                .map_err(|_| r.err(format!("HDT 字典段 {name}：串 #{i} 后缀非 UTF-8")))?;
            let mut s = prev[..prefix as usize].to_string();
            s.push_str(&suf);
            s
        };
        prev = s.clone();
        out.push(s);
    }
    if pos != text.len() {
        return Err(r.err(format!(
            "HDT 字典段 {name}：解码消费 {pos} 字节 ≠ bytes={}",
            text.len()
        )));
    }
    Ok(out)
}

// ---------- 字典串 → Term ----------

/// 字典串分类：`_:` bnode（会话重标签）/ `"` 字面量（宽松切分）/ 其余裸 IRI。
fn dict_string_to_term(s: &str, session: u64) -> Result<Term, RdfError> {
    let err = |kind: &str| RdfError::Parse {
        line: 0,
        col: 0,
        kind: format!("HDT 字典串 {s:?}：{kind}"),
    };
    if s.is_empty() {
        return Err(err("空串"));
    }
    if let Some(rest) = s.strip_prefix("_:") {
        if rest.is_empty()
            || !rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(err("bnode 标签非法字符"));
        }
        return Ok(Term::BlankNode(super::scope_bnode_label(session, s)));
    }
    if s.starts_with('"') {
        return parse_hdt_literal(s).map(Term::Literal);
    }
    // 裸 IRI：fail-closed 拒空白/控制字符（IRI 合法性最小护栏）
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(err("IRI 含空白/控制字符"));
    }
    Ok(Term::NamedNode(NamedNode::new(s)))
}

/// HDT 字典字面量宽松切分：后缀优先（末位 `"^^<dt>` 或 `"@lang`），
/// 值区 NT 转义展开；未知转义/裸控制字符原样保留。
/// （严格 NT 词法不适用——官方样本含未转义引号/裸 CR-LF 实例。）
fn parse_hdt_literal(s: &str) -> Result<Literal, RdfError> {
    let err = |kind: &str| RdfError::Parse {
        line: 0,
        col: 0,
        kind: format!("HDT 字面量 {s:?}：{kind}"),
    };
    let (value_raw, datatype, lang): (&str, Option<String>, Option<String>) = if let Some(idx) =
        s.rfind("\"^^<")
    {
        if !s.ends_with('>') {
            return Err(err("datatype 后缀未以 > 闭合"));
        }
        let dt = &s[idx + 4..s.len() - 1];
        if dt.is_empty() {
            return Err(err("空 datatype IRI"));
        }
        (&s[1..idx], Some(dt.to_string()), None)
    } else if let Some(idx) = s.rfind("\"@") {
        let tag = &s[idx + 2..];
        let valid = !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if valid {
            (&s[1..idx], None, Some(tag.to_string()))
        } else if s.ends_with('"') {
            (&s[1..s.len() - 1], None, None)
        } else {
            return Err(err("字面量未闭合"));
        }
    } else if s.ends_with('"') && s.len() >= 2 {
        (&s[1..s.len() - 1], None, None)
    } else {
        return Err(err("字面量未闭合"));
    };
    let lexical = unescape_hdt(value_raw);
    let mut lit = Literal {
        lexical,
        datatype: datatype.map(NamedNode::new),
        lang,
        dir: None,
    };
    lit.canonicalize();
    Ok(lit)
}

/// 值区转义展开：NT 转义族（\t\n\r\b\f\"\'\\ XXX
/// 未知转义原样保留（lenient 臂——HDT 字典串词法未规范化）。
fn unescape_hdt(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            None => out.push('\\'),
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some('\\') => out.push('\\'),
            Some(e @ ('u' | 'U')) => {
                let n = if e == 'u' { 4 } else { 8 };
                let mut code: u32 = 0;
                let mut ok = true;
                for _ in 0..n {
                    match chars.next().and_then(|h| h.to_digit(16)) {
                        Some(d) => code = code * 16 + d,
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    } else {
                        out.push('\\');
                        out.push(e);
                    }
                } else {
                    out.push('\\');
                    out.push(e);
                }
            }
            // 未知转义：原样保留（lenient）
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    out
}

// ---------- 文档级装载 ----------

fn parse_document(buf: &[u8]) -> Result<Vec<Quad>, RdfError> {
    let r = &mut Reader::new(buf);
    let session = super::next_bnode_session();

    // 全局 CI：格式必须是 HDTv1
    let global = read_control_info(r, CI_GLOBAL, "global")?;
    if global.format != "<http://purl.org/HDT/hdt#HDTv1>" {
        return Err(r.err(format!(
            "HDT global：格式 {} 非 HDTv1（HDT v2 等变体 fail-closed）",
            global.format
        )));
    }

    // 头 CI + 原始 NTriples 头数据（length 字节；无数据 CRC——PlainHeader 实证）
    let header = read_control_info(r, CI_HEADER, "header")?;
    let length: usize = header
        .props
        .get("length")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| r.err("HDT header：缺 length 属性"))?;
    r.take(length)?; // 头数据跳过（元信息不产出三元组）

    // 字典 CI：四段 PFC（dictionaryFour / dictionaryLiteral 同构）
    let dict = read_control_info(r, CI_DICTIONARY, "dictionary")?;
    match dict.format.as_str() {
        "<http://purl.org/HDT/hdt#dictionaryFour>"
        | "<http://purl.org/HDT/hdt#dictionaryLiteral>" => {}
        other => {
            return Err(r.err(format!(
                "HDT dictionary：格式 {other} 非四段 PFC（fail-closed）"
            )));
        }
    }
    let shared = read_pfc_section(r, "shared")?;
    let subjects = read_pfc_section(r, "subjects")?;
    let predicates = read_pfc_section(r, "predicates")?;
    let objects = read_pfc_section(r, "objects")?;

    // 三元组 CI：BitmapTriples + 控件序断言（order=1 即 SPO——Y ordered）
    let triples = read_control_info(r, CI_TRIPLES, "triples")?;
    if triples.format != "<http://purl.org/HDT/hdt#triplesBitmap>" {
        return Err(r.err(format!(
            "HDT triples：格式 {} 非 BitmapTriples（triplesList/QuadTriples 等 fail-closed）",
            triples.format
        )));
    }
    match triples.props.get("order").map(String::as_str) {
        Some("1") => {}
        other => {
            return Err(r.err(format!(
                "HDT triples：控件序 order={other:?} 非 SPO(1)（fail-closed）"
            )));
        }
    }
    let bitmap_y = read_bitmap(r, "bitmapY")?;
    let bitmap_z = read_bitmap(r, "bitmapZ")?;
    let arr_y = read_int_sequence(r, "arrayY")?;
    let arr_z = read_int_sequence(r, "arrayZ")?;
    if arr_y.len() as u64 != bitmap_y.nbits || arr_z.len() as u64 != bitmap_z.nbits {
        return Err(r.err("HDT triples：序列长度与位图位数不一致"));
    }
    // 尾部忽略（.hdt 可追加索引段——装载面不消费）

    // 字典 id 解析闭包（1-based；shared 先行——FourSectionDictionary idToString 语义：
    // subject/object id ≤ |shared| 命中 shared 段，否则偏移进 subjects/objects 段；
    // predicate 直接索引 predicates 段）
    let nshared = shared.len() as u64;
    let resolve = |id: u64, sec: &[String], is_subject_or_object: bool| -> Result<Term, RdfError> {
        if id == 0 {
            return Err(r.err("HDT triples：字典 id=0 非法"));
        }
        let (table, local) = if is_subject_or_object && id <= nshared {
            (&shared[..], id)
        } else if is_subject_or_object {
            (sec, id - nshared)
        } else {
            (sec, id)
        };
        let Some(s) = table.get((local - 1) as usize) else {
            return Err(r.err(format!("HDT triples：字典 id={id} 超出段")));
        };
        dict_string_to_term(s, session)
    };

    // BitmapTriples 顺序展开：bitmapY 1 位 = 该主语 Y 组末项；bitmapZ 1 位 = 该 (s,p) Z 组末项
    let mut out = Vec::new();
    let mut yi: u64 = 0;
    let mut zi: u64 = 0;
    let mut x: u64 = 1;
    while yi < bitmap_y.nbits {
        let y = arr_y[yi as usize];
        let y_end = bitmap_y.access(yi);
        yi += 1;
        loop {
            if zi >= bitmap_z.nbits {
                return Err(r.err("HDT triples：Z 流先于 Y 组耗尽"));
            }
            let z = arr_z[zi as usize];
            let z_end = bitmap_z.access(zi);
            zi += 1;
            let s = resolve(x, &subjects, true)?;
            let p_term = resolve(y, &predicates, false)?;
            let Term::NamedNode(p) = p_term else {
                return Err(r.err("HDT triples：谓语非 IRI"));
            };
            let o = resolve(z, &objects, true)?;
            out.push(Quad::triple(s, p, o));
            if z_end {
                break;
            }
        }
        if y_end {
            x += 1;
        }
    }
    if zi != bitmap_z.nbits {
        return Err(r.err("HDT triples：Z 流残余未消费"));
    }
    Ok(out)
}
