//! N-Triples / N-Quads 1.2 零拷贝 SWAR 快路径解析器（Issue `#214`）。
//!
//! - 纯安全 Rust（零 `unsafe`），仅使用 `u64` SWAR 位运算，原生兼容 `x86_64`、`aarch64` 与 `wasm32`。
//! - 任何转义、`<<`、`@lang--dir`、非 ASCII bnode、闭引号后空白接 `@`/`^`、异常字符或尾部垃圾均无缝回退至 `parse_nt12_line`。
//! - 单趟 `VERSION` 指令检测复用 `ntriples_star::try_parse_version_directive`，回调 `on_version(line_no, is_basic)`，不在块内就地改写 `version_basic`。

use super::ntriples_star::{parse_nt12_line, parse_star_byte_chunk, try_parse_version_directive};
use crate::error::RdfError;
use crate::term::{Quad, RDF_DIR_LANG_STRING, RDF_LANG_STRING, XSD_STRING};

const LO_U64: u64 = 0x0101_0101_0101_0101;
const HI_U64: u64 = 0x8080_8080_8080_8080;
const SPLAT_NL: u64 = (b'\n' as u64) * LO_U64;
const SPLAT_CR: u64 = (b'\r' as u64) * LO_U64;
const SPLAT_GT: u64 = (b'>' as u64) * LO_U64;
const SPLAT_LT: u64 = (b'<' as u64) * LO_U64;
const SPLAT_DQ: u64 = (b'"' as u64) * LO_U64;
const SPLAT_BS: u64 = (b'\\' as u64) * LO_U64;
const SPLAT_LC: u64 = (b'{' as u64) * LO_U64;
const SPLAT_RC: u64 = (b'}' as u64) * LO_U64;
const SPLAT_PIPE: u64 = (b'|' as u64) * LO_U64;
const SPLAT_CARET: u64 = (b'^' as u64) * LO_U64;
const SPLAT_BT: u64 = (b'`' as u64) * LO_U64;
const SPLAT_21: u64 = 0x21u64 * LO_U64;

#[inline]
fn has_zero_u64(v: u64) -> u64 {
    v.wrapping_sub(LO_U64) & !v & HI_U64
}

#[inline]
fn has_lt_21_u64(v: u64) -> u64 {
    v.wrapping_sub(SPLAT_21) & !v & HI_U64
}

/// 纯安全 SWAR 单字节查找（返回首个匹配下标）。
#[inline]
pub fn find_byte_swar(bytes: &[u8], needle: u8) -> Option<usize> {
    let splat = (needle as u64) * LO_U64;
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        let word = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let mask = has_zero_u64(word ^ splat);
        if mask != 0 {
            return Some(i + (mask.trailing_zeros() as usize / 8));
        }
        i += 8;
    }
    while i < bytes.len() {
        if bytes[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 纯安全 SWAR 换行符计数。
#[inline]
pub fn count_newlines_swar(bytes: &[u8]) -> usize {
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        let word = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let x = word ^ SPLAT_NL;
        let non_zero = ((x & !HI_U64).wrapping_add(!HI_U64) | x) & HI_U64;
        let is_zero = non_zero ^ HI_U64;
        count += is_zero.count_ones() as usize;
        i += 8;
    }
    for &b in &bytes[i..] {
        if b == b'\n' {
            count += 1;
        }
    }
    count
}

/// 零拷贝借用词项。`BlankNode` 载荷为不含 `_:` 的原始标签，调用方须用 `write_scoped_bnode_label` / `scope_bnode_label` 域化。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowedTerm<'a> {
    NamedNode(&'a str),
    BlankNode(&'a str),
    Literal {
        lexical: &'a str,
        /// 已归一化：`xsd:string` 传 `None`。
        datatype: Option<&'a str>,
        lang: Option<&'a str>,
    },
}

/// 零拷贝借用四元组（`p` 与 `g` 恒为已校验绝对 IRI）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BorrowedQuad<'a> {
    pub g: Option<&'a str>,
    pub s: BorrowedTerm<'a>,
    pub p: &'a str,
    pub o: BorrowedTerm<'a>,
}

#[inline]
fn skip_ascii_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && matches!(b[*pos], b' ' | b'\t') {
        *pos += 1;
    }
}

#[inline]
fn has_scheme(iri: &[u8]) -> bool {
    match iri.iter().position(|&b| b == b':') {
        Some(colon) => !iri[..colon].contains(&b'/'),
        None => false,
    }
}

#[inline]
fn is_illegal_iri_byte(b: u8) -> bool {
    b <= 0x20 || matches!(b, b'\\' | b'<' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`')
}

#[inline]
fn parse_fast_iri<'a>(line: &'a str, b: &[u8], pos: &mut usize) -> Option<&'a str> {
    if b.get(*pos) != Some(&b'<') || b.get(*pos + 1) == Some(&b'<') {
        return None;
    }
    *pos += 1;
    let start = *pos;
    let mut i = *pos;
    while i + 8 <= b.len() {
        let word = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let mask = has_zero_u64(word ^ SPLAT_GT)
            | has_zero_u64(word ^ SPLAT_BS)
            | has_lt_21_u64(word)
            | has_zero_u64(word ^ SPLAT_LT)
            | has_zero_u64(word ^ SPLAT_DQ)
            | has_zero_u64(word ^ SPLAT_LC)
            | has_zero_u64(word ^ SPLAT_RC)
            | has_zero_u64(word ^ SPLAT_PIPE)
            | has_zero_u64(word ^ SPLAT_CARET)
            | has_zero_u64(word ^ SPLAT_BT);
        if mask != 0 {
            break;
        }
        i += 8;
    }
    while i < b.len() {
        let c = b[i];
        if c == b'>' {
            let iri_bytes = &b[start..i];
            if !has_scheme(iri_bytes) {
                return None;
            }
            *pos = i + 1;
            return Some(&line[start..i]);
        }
        if is_illegal_iri_byte(c) {
            return None;
        }
        i += 1;
    }
    None
}

#[inline]
fn is_bnode_body_ascii(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

#[inline]
fn parse_fast_bnode<'a>(line: &'a str, b: &[u8], pos: &mut usize) -> Option<&'a str> {
    if b.get(*pos) != Some(&b'_') || b.get(*pos + 1) != Some(&b':') {
        return None;
    }
    let start = *pos + 2;
    let first = *b.get(start)?;
    if !(first.is_ascii_alphabetic() || first == b'_' || first.is_ascii_digit()) {
        return None;
    }
    let mut i = start + 1;
    loop {
        while i < b.len() && is_bnode_body_ascii(b[i]) {
            i += 1;
        }
        if i < b.len() && b[i] >= 0x80 {
            return None;
        }
        if i < b.len() && b[i] == b'.' && i + 1 < b.len() {
            let next = b[i + 1];
            if next >= 0x80 {
                return None;
            }
            if is_bnode_body_ascii(next) {
                i += 1;
                continue;
            }
        }
        break;
    }
    *pos = i;
    Some(&line[start..i])
}

#[inline]
fn is_valid_bcp47_no_dir(tag: &[u8]) -> bool {
    if tag.is_empty() || !tag[0].is_ascii_alphabetic() {
        return false;
    }
    let mut seg_len = 0usize;
    for &c in tag {
        if c == b'-' {
            if seg_len == 0 || seg_len > 8 {
                return false;
            }
            seg_len = 0;
        } else if c.is_ascii_alphanumeric() {
            seg_len += 1;
            if seg_len > 8 {
                return false;
            }
        } else {
            return false;
        }
    }
    seg_len > 0 && seg_len <= 8
}

#[inline]
fn parse_fast_literal<'a>(line: &'a str, b: &[u8], pos: &mut usize) -> Option<BorrowedTerm<'a>> {
    if b.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let start = *pos;
    let mut i = *pos;
    while i + 8 <= b.len() {
        let word = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let mask = has_zero_u64(word ^ SPLAT_DQ)
            | has_zero_u64(word ^ SPLAT_BS)
            | has_zero_u64(word ^ SPLAT_NL)
            | has_zero_u64(word ^ SPLAT_CR);
        if mask != 0 {
            break;
        }
        i += 8;
    }
    while i < b.len() {
        match b[i] {
            b'"' => break,
            b'\\' | b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    if i >= b.len() || b[i] != b'"' {
        return None;
    }
    let lex = &line[start..i];
    i += 1;
    if i < b.len() && b[i] == b'@' {
        i += 1;
        let lstart = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-') {
            i += 1;
        }
        let tag = &b[lstart..i];
        if !is_valid_bcp47_no_dir(tag) {
            return None;
        }
        *pos = i;
        return Some(BorrowedTerm::Literal {
            lexical: lex,
            datatype: None,
            lang: Some(&line[lstart..i]),
        });
    }
    if i + 2 <= b.len() && b[i] == b'^' && b[i + 1] == b'^' {
        i += 2;
        if i >= b.len() || b[i] != b'<' {
            return None;
        }
        let dt = parse_fast_iri(line, b, &mut i)?;
        if dt == RDF_LANG_STRING || dt == RDF_DIR_LANG_STRING {
            return None;
        }
        let norm_dt = if dt == XSD_STRING { None } else { Some(dt) };
        *pos = i;
        return Some(BorrowedTerm::Literal {
            lexical: lex,
            datatype: norm_dt,
            lang: None,
        });
    }
    if i < b.len() && matches!(b[i], b' ' | b'\t') {
        let mut peek = i;
        skip_ascii_ws(b, &mut peek);
        // RDF 1.2 extra_whitespace-03/04：闭引号后空白接 `@` 或 `^^` 交由原解析器处理
        if peek < b.len() && matches!(b[peek], b'@' | b'^') {
            return None;
        }
        *pos = peek;
        return Some(BorrowedTerm::Literal {
            lexical: lex,
            datatype: None,
            lang: None,
        });
    }
    *pos = i;
    Some(BorrowedTerm::Literal {
        lexical: lex,
        datatype: None,
        lang: None,
    })
}

#[inline]
fn try_parse_nt12_fast<'a>(line: &'a str, allow_graph: bool) -> Option<BorrowedQuad<'a>> {
    let b = line.as_bytes();
    let mut pos = 0usize;
    skip_ascii_ws(b, &mut pos);
    let s = match *b.get(pos)? {
        b'<' => BorrowedTerm::NamedNode(parse_fast_iri(line, b, &mut pos)?),
        b'_' => BorrowedTerm::BlankNode(parse_fast_bnode(line, b, &mut pos)?),
        _ => return None,
    };
    skip_ascii_ws(b, &mut pos);
    let p = parse_fast_iri(line, b, &mut pos)?;
    skip_ascii_ws(b, &mut pos);
    let o = match *b.get(pos)? {
        b'<' => BorrowedTerm::NamedNode(parse_fast_iri(line, b, &mut pos)?),
        b'"' => parse_fast_literal(line, b, &mut pos)?,
        b'_' => BorrowedTerm::BlankNode(parse_fast_bnode(line, b, &mut pos)?),
        _ => return None,
    };
    skip_ascii_ws(b, &mut pos);
    let g = if pos >= b.len() || b[pos] == b'.' {
        None
    } else if allow_graph && b[pos] == b'<' {
        let g_iri = parse_fast_iri(line, b, &mut pos)?;
        skip_ascii_ws(b, &mut pos);
        Some(g_iri)
    } else {
        return None;
    };
    if b.get(pos) != Some(&b'.') {
        return None;
    }
    pos += 1;
    skip_ascii_ws(b, &mut pos);
    if pos < b.len() && b[pos] != b'#' {
        return None;
    }
    Some(BorrowedQuad { g, s, p, o })
}

/// 零拷贝 SWAR 分块解析 N-Triples/N-Quads 1.2 字节块。
///
/// - 整块一次 `std::str::from_utf8` 校验；失败则整体回退 `parse_star_byte_chunk` 精确定位行/列；
/// - 遇 `VERSION` 指令行调用 `try_parse_version_directive` 与 `on_version(line_no, is_basic)`，不就地改写 `version_basic`；
/// - 复杂行回退 `parse_nt12_line` 并以已域化的 `Quad` 调用 `on_owned`（调用方严禁对 `on_owned` 的 `BlankNode` 二次加前缀）。
#[allow(clippy::too_many_arguments)]
pub fn parse_star_byte_chunk_borrowed<FV, FB, FO, E>(
    chunk: &[u8],
    start_line: usize,
    allow_graph: bool,
    bnode_session: u64,
    version_basic: bool,
    mut on_version: FV,
    mut on_borrowed: FB,
    mut on_owned: FO,
) -> Result<(), E>
where
    FV: FnMut(usize, bool) -> Result<(), E>,
    FB: FnMut(BorrowedQuad<'_>) -> Result<(), E>,
    FO: FnMut(Quad) -> Result<(), E>,
    E: From<RdfError>,
{
    let text = match std::str::from_utf8(chunk) {
        Ok(s) => s,
        Err(_) => {
            return parse_star_byte_chunk(
                chunk,
                start_line,
                allow_graph,
                bnode_session,
                version_basic,
                on_owned,
            );
        }
    };
    let mut rem = text;
    let mut idx = 0usize;
    loop {
        let (raw_line, next_rem) = match find_byte_swar(rem.as_bytes(), b'\n') {
            Some(nl) => (&rem[..nl], Some(&rem[nl + 1..])),
            None => (rem, None),
        };
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let ln = start_line + idx;
        idx += 1;
        let t = line.trim();
        if !(t.is_empty() || t.starts_with('#')) {
            let ascii_trimmed = line.trim_start_matches([' ', '\t']);
            if ascii_trimmed.starts_with("VERSION")
                && ascii_trimmed.as_bytes()["VERSION".len()..]
                    .first()
                    .is_some_and(|&ch| ch == b' ' || ch == b'\t')
            {
                if let Some(res) = try_parse_version_directive(line, ln) {
                    let is_basic = res.map_err(E::from)?;
                    on_version(ln, is_basic)?;
                    if let Some(n) = next_rem {
                        rem = n;
                        continue;
                    }
                    break;
                }
            }
            if let Some(bq) = try_parse_nt12_fast(line, allow_graph) {
                on_borrowed(bq)?;
            } else if let Some(q) =
                parse_nt12_line(line, ln, allow_graph, bnode_session, version_basic)
                    .map_err(E::from)?
            {
                on_owned(q)?;
            }
        }
        if let Some(n) = next_rem {
            rem = n;
        } else {
            break;
        }
    }
    Ok(())
}
