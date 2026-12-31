//! 64-bit `TermId` 内联数值/日期保序编码与零堆规范词法双向核（Issue `#151`）
//!
//! - 纯整型 + `[u8; 32]` / `[u8; 64]` 栈缓冲算术，无任何 OS/文件系统/堆分配依赖，原生支持 `wasm32-unknown-unknown`。
//! - 高 4 位（`id >> 60`）分区：`0xA` Boolean、`0xB` Integer、`0xC` Decimal、`0xD` Double、`0xE` DateTime。
//! - 所有正逆向编解码均严格履行四重独立契约与 `canonical_bytes(decode(id)) == original_lexical` 双射。

use crate::datetime::{civil_from_days, days_from_civil, days_in_month};
use crate::dict::{
    term_id_top_nibble, TermId, INLINE_PAYLOAD_MASK, INLINE_TAG_BOOLEAN, INLINE_TAG_DATETIME,
    INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE, INLINE_TAG_INTEGER, INLINE_ZERO_BIAS,
};
use crate::error::RdfError;
use crate::term::{Literal, NamedNode, Term};
use core::fmt::Write as _;

pub const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
pub const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
pub const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
pub const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
pub const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

const Z: u64 = INLINE_ZERO_BIAS;
const MASK60: u64 = INLINE_PAYLOAD_MASK;
const MANT_MASK: u64 = (1u64 << 52) - 1;
const DBL_MIN_MAG: u64 = 1u64 << 52;

/// `0xB` 与定标 `0xC` 的对称载荷边界：`[-2^59, 2^59 - 1]`
pub const INLINE_SIGNED_MIN: i64 = -(1i64 << 59);
pub const INLINE_SIGNED_MAX: i64 = (1i64 << 59) - 1;

/// `0xE` 外推公历 UTC 范围 `[0000-01-01T00:00:00Z, 9999-12-31T23:59:59.999999Z]`
pub const INLINE_DT_MIN_US: i64 = -62_167_219_200_000_000;
pub const INLINE_DT_MAX_US: i64 = 253_402_300_799_999_999;

pub const INLINE_BOOL_FALSE_ID: TermId = (INLINE_TAG_BOOLEAN as u64) << 60;
pub const INLINE_BOOL_TRUE_ID: TermId = ((INLINE_TAG_BOOLEAN as u64) << 60) | 1;

pub const INLINE_INT_MIN_ID: TermId = (INLINE_TAG_INTEGER as u64) << 60;
pub const INLINE_INT_MAX_ID: TermId = ((INLINE_TAG_INTEGER as u64) << 60) | MASK60;

pub const INLINE_DEC_MIN_ID: TermId = (INLINE_TAG_DECIMAL as u64) << 60;
pub const INLINE_DEC_MAX_ID: TermId = ((INLINE_TAG_DECIMAL as u64) << 60) | MASK60;

pub const INLINE_DBL_MIN_ID: TermId = 0xD000_0000_0000_0001;
pub const INLINE_DBL_NEG_SUB_ZERO_ID: TermId = 0xD7F0_0000_0000_0000;
pub const INLINE_DBL_ZERO_ID: TermId = 0xD800_0000_0000_0000;
pub const INLINE_DBL_POS_ABOVE_ZERO_ID: TermId = 0xD810_0000_0000_0000;
pub const INLINE_DBL_MAX_ID: TermId = 0xDFFF_FFFF_FFFF_FFFF;

pub const INLINE_DT_MIN_ID: TermId = 0xE723_233E_56E9_0000;
pub const INLINE_DT_MAX_ID: TermId = 0xEB84_440C_CC73_5FFF;

/// 纯栈字节缓冲写手（零堆分配）
struct StackBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> StackBuf<'a> {
    #[inline]
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    #[inline]
    fn push_byte(&mut self, b: u8) -> Result<(), core::fmt::Error> {
        if self.len >= self.buf.len() {
            return Err(core::fmt::Error);
        }
        self.buf[self.len] = b;
        self.len += 1;
        Ok(())
    }

    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), core::fmt::Error> {
        if self.len + bytes.len() > self.buf.len() {
            return Err(core::fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }

    fn push_u64_decimal(&mut self, mut v: u64) -> Result<(), core::fmt::Error> {
        let mut digits = [0u8; 20];
        let mut idx = digits.len();
        if v == 0 {
            return self.push_byte(b'0');
        }
        while v > 0 {
            idx -= 1;
            digits[idx] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&digits[idx..])
    }

    fn push_fixed_digits(&mut self, mut v: u64, width: usize) -> Result<(), core::fmt::Error> {
        let mut digits = [b'0'; 8];
        for i in (0..width).rev() {
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&digits[..width])
    }
}

impl core::fmt::Write for StackBuf<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.push_bytes(s.as_bytes())
    }
}

/// 零堆固定容量高精度无符号大整数（`40 × 32 = 1280 bit`，覆盖全 `f64` 范围精确中点比较）
#[derive(Clone)]
struct StackBigUint {
    limbs: [u32; 40],
    len: usize,
}

impl StackBigUint {
    fn from_u64(v: u64) -> Self {
        let mut out = Self {
            limbs: [0u32; 40],
            len: 0,
        };
        if v == 0 {
            return out;
        }
        out.limbs[0] = v as u32;
        let hi = (v >> 32) as u32;
        if hi > 0 {
            out.limbs[1] = hi;
            out.len = 2;
        } else {
            out.len = 1;
        }
        out
    }

    fn mul_u32(&mut self, factor: u32) {
        if self.len == 0 || factor == 1 {
            return;
        }
        if factor == 0 {
            self.len = 0;
            return;
        }
        let mut carry = 0u64;
        let f = factor as u64;
        for i in 0..self.len {
            let prod = (self.limbs[i] as u64) * f + carry;
            self.limbs[i] = prod as u32;
            carry = prod >> 32;
        }
        if carry > 0 {
            debug_assert!(self.len < self.limbs.len());
            self.limbs[self.len] = carry as u32;
            self.len += 1;
        }
    }

    fn mul_pow5(&mut self, mut exp: u32) {
        const POW5_13: u32 = 1_220_703_125; // 5^13 < 2^31
        while exp >= 13 {
            self.mul_u32(POW5_13);
            exp -= 13;
        }
        if exp > 0 {
            let mut f = 1u32;
            for _ in 0..exp {
                f *= 5;
            }
            self.mul_u32(f);
        }
    }

    fn shl(&mut self, bits: u32) {
        if self.len == 0 || bits == 0 {
            return;
        }
        let word_shift = (bits / 32) as usize;
        let bit_shift = bits % 32;
        if bit_shift == 0 {
            debug_assert!(self.len + word_shift <= self.limbs.len());
            for i in (0..self.len).rev() {
                self.limbs[i + word_shift] = self.limbs[i];
            }
            for i in 0..word_shift {
                self.limbs[i] = 0;
            }
            self.len += word_shift;
        } else {
            let top_carry = self.limbs[self.len - 1] >> (32 - bit_shift);
            let new_len = self.len + word_shift + usize::from(top_carry > 0);
            debug_assert!(new_len <= self.limbs.len());
            if top_carry > 0 {
                self.limbs[self.len + word_shift] = top_carry;
            }
            for i in (0..self.len).rev() {
                let lo = self.limbs[i] << bit_shift;
                let prev_hi = if i > 0 {
                    self.limbs[i - 1] >> (32 - bit_shift)
                } else {
                    0
                };
                self.limbs[i + word_shift] = lo | prev_hi;
            }
            for i in 0..word_shift {
                self.limbs[i] = 0;
            }
            self.len = new_len;
        }
    }

    fn cmp_val(&self, other: &Self) -> core::cmp::Ordering {
        if self.len != other.len {
            return self.len.cmp(&other.len);
        }
        for i in (0..self.len).rev() {
            if self.limbs[i] != other.limbs[i] {
                return self.limbs[i].cmp(&other.limbs[i]);
            }
        }
        core::cmp::Ordering::Equal
    }
}

/// 精确比较 `abs_v` 与两相邻等价十进制候选 `(lo_sig * 10^pow10, (lo_sig + 1) * 10^pow10)` 之中点：
/// `2 * abs_v = m * 2^(e2 + 1)` vs `(2 * lo_sig + 1) * 10^pow10`
fn cmp_f64_vs_midpoint(abs_v: f64, lo_sig: u64, pow10: i32) -> core::cmp::Ordering {
    let bits = abs_v.to_bits();
    let raw_exp = ((bits >> 52) & 0x7FF) as i32;
    let mant = bits & MANT_MASK;
    let (m, e2) = if raw_exp == 0 {
        (mant, -1074i32)
    } else {
        ((1u64 << 52) | mant, raw_exp - 1075)
    };
    let e_lhs = e2 + 1;
    let a2 = (e_lhs - pow10).max(0) as u32;
    let b2 = (pow10 - e_lhs).max(0) as u32;
    let a5 = (-pow10).max(0) as u32;
    let b5 = pow10.max(0) as u32;

    let mut lhs = StackBigUint::from_u64(m);
    lhs.mul_pow5(a5);
    lhs.shl(a2);

    let mut rhs = StackBigUint::from_u64(lo_sig * 2 + 1);
    rhs.mul_pow5(b5);
    rhs.shl(b2);

    lhs.cmp_val(&rhs)
}

fn decimal_digits_len(mut v: u64) -> usize {
    if v == 0 {
        return 1;
    }
    let mut n = 0usize;
    while v > 0 {
        n += 1;
        v /= 10;
    }
    n
}

fn parse_sig_exp_from_upper_exp(slice: &[u8]) -> Option<(u64, usize, i32)> {
    let e_pos = slice.iter().position(|&b| b == b'E')?;
    let mant = &slice[..e_pos];
    let exp_bytes = &slice[e_pos + 1..];
    let dec_exp: i32 = core::str::from_utf8(exp_bytes).ok()?.parse().ok()?;
    let mut sig = 0u64;
    let mut digits_len = 0usize;
    for &b in mant {
        if b == b'.' {
            continue;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        sig = sig.checked_mul(10)?.checked_add((b - b'0') as u64)?;
        digits_len += 1;
    }
    if digits_len == 0 {
        return None;
    }
    Some((sig, digits_len, dec_exp))
}

/// 纯栈将 `(neg, sig, pow10)` 格式化为规范科学计数法（`d0.digitsEexp` / `.0` / 去尾零 / 指数去 `+` 与前导 `0`）
fn format_sig_exp(neg: bool, sig: u64, pow10: i32, out: &mut [u8; 32]) -> Option<usize> {
    let mut digits = [0u8; 20];
    let mut idx = digits.len();
    let mut rem = sig;
    if rem == 0 {
        return None;
    }
    while rem > 0 {
        idx -= 1;
        digits[idx] = b'0' + (rem % 10) as u8;
        rem /= 10;
    }
    let d_slice = &digits[idx..];
    let dec_exp = pow10 + (d_slice.len() as i32 - 1);
    let mut trimmed_len = d_slice.len();
    while trimmed_len > 1 && d_slice[trimmed_len - 1] == b'0' {
        trimmed_len -= 1;
    }

    let mut w = StackBuf::new(out);
    if neg {
        w.push_byte(b'-').ok()?;
    }
    w.push_byte(d_slice[0]).ok()?;
    if trimmed_len == 1 {
        w.push_bytes(b".0").ok()?;
    } else {
        w.push_byte(b'.').ok()?;
        w.push_bytes(&d_slice[1..trimmed_len]).ok()?;
    }
    w.push_byte(b'E').ok()?;
    if dec_exp < 0 {
        w.push_byte(b'-').ok()?;
        w.push_u64_decimal(dec_exp.unsigned_abs() as u64).ok()?;
    } else {
        w.push_u64_decimal(dec_exp as u64).ok()?;
    }
    Some(w.len)
}

/// 规范 `xsd:double` 栈缓冲格式化核心（独立于 `0xD` 指数窗口，仅拒绝非有限与 `-0.0`）：
/// - 最短往返最近十进制 + **精确 round-ties-to-even 偶舍入平局裁决**（如 `0x430c6bf526340002 -> "1.0000000000000002E15"`）；
/// - 首位 `d0.`、小数位全零补 `.0`、大写 `'E'`、指数去 `'+'` 与前导 `'0'`、`+0.0 -> "0.0E0"`。
pub fn write_canonical_double(v: f64, buf: &mut [u8; 32]) -> Option<&str> {
    if !v.is_finite() || (v == 0.0 && v.is_sign_negative()) {
        return None;
    }
    if v == 0.0 {
        let out = b"0.0E0";
        buf[..out.len()].copy_from_slice(out);
        return core::str::from_utf8(&buf[..out.len()]).ok();
    }
    let neg = v.is_sign_negative();
    let abs_v = v.abs();
    let mut raw = [0u8; 64];
    let raw_len = {
        let mut w = StackBuf::new(&mut raw);
        write!(w, "{abs_v:E}").ok()?;
        w.len
    };
    let (sig, digits_len, dec_exp) = parse_sig_exp_from_upper_exp(&raw[..raw_len])?;
    let pow10 = dec_exp - (digits_len as i32 - 1);
    let mut best_sig = sig;
    let abs_bits = abs_v.to_bits();

    // 对紧邻同宽十进制候选检验精确圆整平局，保证严格最短 round-ties-to-even
    if sig > 1 {
        let lo = sig - 1;
        if lo % 10 != 0 && decimal_digits_len(lo) == digits_len {
            let mut cand_buf = [0u8; 32];
            if let Some(len) = format_sig_exp(false, lo, pow10, &mut cand_buf) {
                if let Ok(s) = core::str::from_utf8(&cand_buf[..len]) {
                    if s.parse::<f64>().ok().map(f64::to_bits) == Some(abs_bits) {
                        let ord = cmp_f64_vs_midpoint(abs_v, lo, pow10);
                        if matches!(ord, core::cmp::Ordering::Less)
                            || (matches!(ord, core::cmp::Ordering::Equal) && lo % 2 == 0)
                        {
                            best_sig = lo;
                        }
                    }
                }
            }
        }
    }
    if best_sig == sig {
        if let Some(hi) = sig.checked_add(1) {
            if hi % 10 != 0 && decimal_digits_len(hi) == digits_len {
                let mut cand_buf = [0u8; 32];
                if let Some(len) = format_sig_exp(false, hi, pow10, &mut cand_buf) {
                    if let Ok(s) = core::str::from_utf8(&cand_buf[..len]) {
                        if s.parse::<f64>().ok().map(f64::to_bits) == Some(abs_bits) {
                            let ord = cmp_f64_vs_midpoint(abs_v, sig, pow10);
                            if matches!(ord, core::cmp::Ordering::Greater)
                                || (matches!(ord, core::cmp::Ordering::Equal) && hi % 2 == 0)
                            {
                                best_sig = hi;
                            }
                        }
                    }
                }
            }
        }
    }

    let len = format_sig_exp(neg, best_sig, pow10, buf)?;
    core::str::from_utf8(&buf[..len]).ok()
}

/// 派生堆分配版本，供表达求值规范输出与 `write_canonical_double` 保持单源等价
pub fn format_canonical_double(v: f64) -> Option<String> {
    let mut buf = [0u8; 32];
    write_canonical_double(v, &mut buf).map(ToOwned::to_owned)
}

/// `0xB` 有符号整数编码（`v ∈ [-2^59, 2^59 - 1]`）
#[inline]
pub fn encode_inline_i64(v: i64) -> Option<TermId> {
    if !(INLINE_SIGNED_MIN..=INLINE_SIGNED_MAX).contains(&v) {
        return None;
    }
    let payload = ((v as u64) ^ Z) & MASK60;
    Some(((INLINE_TAG_INTEGER as u64) << 60) | payload)
}

/// `0xB` 有符号整数解码
#[inline]
pub fn decode_inline_i64(id: TermId) -> Option<i64> {
    if term_id_top_nibble(id) != INLINE_TAG_INTEGER {
        return None;
    }
    let payload = id & MASK60;
    Some((payload as i64) - (Z as i64))
}

/// `0xC` 定标十进制编码（`scaled = value * 10^6 ∈ [-2^59, 2^59 - 1]`）
#[inline]
pub fn encode_inline_decimal_scaled(scaled: i64) -> Option<TermId> {
    if !(INLINE_SIGNED_MIN..=INLINE_SIGNED_MAX).contains(&scaled) {
        return None;
    }
    let payload = ((scaled as u64) ^ Z) & MASK60;
    Some(((INLINE_TAG_DECIMAL as u64) << 60) | payload)
}

/// `0xC` 定标十进制解码
#[inline]
pub fn decode_inline_decimal_scaled(id: TermId) -> Option<i64> {
    if term_id_top_nibble(id) != INLINE_TAG_DECIMAL {
        return None;
    }
    let payload = id & MASK60;
    Some((payload as i64) - (Z as i64))
}

/// `0xC` 混合 `Double` 单源转值助手（`V7-F02`）：
/// 剔除多余尾随 `10` 因子至 `scale ∈ 1..=6` 后算 `(m as f64) / 10f64.powi(scale)`，
/// 消除 `|scaled| > 2^53` 时直接 `/ 1e6` 引起的双舍入漂移（如 `500000000001.1`），
/// 保证全 `2^60` 内联值与 `Decimal::parse(lex).as_f64()` `f64::to_bits()` 逐比特相等。
#[inline]
pub fn inline_dec_as_f64_exact(scaled: i64) -> f64 {
    let mut m = scaled;
    let mut scale = 6i32;
    while scale > 1 && m % 10 == 0 {
        m /= 10;
        scale -= 1;
    }
    (m as f64) / 10f64.powi(scale)
}

/// `0xD` 双精度浮点保序编码（接收 `+0.0` 及 `2^-63 <= abs(v) < 2^64` 有限浮点；拒 `-0.0` / `NaN` / `±INF` / 其余指数）
#[inline]
pub fn encode_inline_f64(v: f64) -> Option<TermId> {
    if !v.is_finite() || (v == 0.0 && v.is_sign_negative()) {
        return None;
    }
    let bits = v.to_bits();
    if bits == 0 {
        return Some(INLINE_DBL_ZERO_ID);
    }
    let sign = (bits >> 63) != 0;
    let raw_exp = (bits >> 52) & 0x7FF;
    let mant = bits & MANT_MASK;
    if !(960..=1086).contains(&raw_exp) {
        return None;
    }
    let mag = ((raw_exp - 959) << 52) | mant;
    let payload = if sign { Z - mag } else { Z + mag };
    Some(((INLINE_TAG_DOUBLE as u64) << 60) | payload)
}

/// `0xD` 双精度浮点解码；遇到保留/非法载荷（`payload == 0` 或双零缝隙 `0 < payload.abs_diff(Z) < 2^52`）立即返错
#[inline]
pub fn decode_inline_f64(id: TermId) -> Result<f64, RdfError> {
    if term_id_top_nibble(id) != INLINE_TAG_DOUBLE {
        return Err(RdfError::Decode(
            "expected 0xD double inline term id".into(),
        ));
    }
    let payload = id & MASK60;
    if payload == 0 || (payload != Z && payload.abs_diff(Z) < DBL_MIN_MAG) {
        return Err(RdfError::Decode(format!(
            "reserved or invalid 0xD double payload: {id:#018x}"
        )));
    }
    if payload == Z {
        return Ok(0.0);
    }
    let sign = payload < Z;
    let mag = payload.abs_diff(Z);
    let raw_exp = (mag >> 52) + 959;
    let mant = mag & MANT_MASK;
    let bits = ((sign as u64) << 63) | (raw_exp << 52) | mant;
    Ok(f64::from_bits(bits))
}

/// 求 `0xD` 严格前驱合法内联 ID（精确跨越双零缝隙，`D_MIN` 时返回 `None`）
#[inline]
pub fn prev_valid_double_id(id: TermId) -> Option<TermId> {
    if decode_inline_f64(id).is_err() || id <= INLINE_DBL_MIN_ID {
        return None;
    }
    if id == INLINE_DBL_POS_ABOVE_ZERO_ID {
        Some(INLINE_DBL_ZERO_ID)
    } else if id == INLINE_DBL_ZERO_ID {
        Some(INLINE_DBL_NEG_SUB_ZERO_ID)
    } else {
        Some(id - 1)
    }
}

/// 求 `0xD` 严格后继合法内联 ID（精确跨越双零缝隙，`D_MAX` 时返回 `None`）
#[inline]
pub fn next_valid_double_id(id: TermId) -> Option<TermId> {
    if decode_inline_f64(id).is_err() || id >= INLINE_DBL_MAX_ID {
        return None;
    }
    if id == INLINE_DBL_NEG_SUB_ZERO_ID {
        Some(INLINE_DBL_ZERO_ID)
    } else if id == INLINE_DBL_ZERO_ID {
        Some(INLINE_DBL_POS_ABOVE_ZERO_ID)
    } else {
        Some(id + 1)
    }
}

/// `0xE` UTC 日期时间编码（`us ∈ [INLINE_DT_MIN_US, INLINE_DT_MAX_US]`）
#[inline]
pub fn encode_inline_datetime_us(us: i64) -> Option<TermId> {
    if !(INLINE_DT_MIN_US..=INLINE_DT_MAX_US).contains(&us) {
        return None;
    }
    let payload = ((us as u64) ^ Z) & MASK60;
    Some(((INLINE_TAG_DATETIME as u64) << 60) | payload)
}

/// `0xE` UTC 日期时间解码；超出 `0000..=9999` 微秒范围一律返 `Err`
#[inline]
pub fn decode_inline_datetime_us(id: TermId) -> Result<i64, RdfError> {
    if term_id_top_nibble(id) != INLINE_TAG_DATETIME {
        return Err(RdfError::Decode(
            "expected 0xE dateTime inline term id".into(),
        ));
    }
    let payload = id & MASK60;
    let us = (payload as i64) - (Z as i64);
    if !(INLINE_DT_MIN_US..=INLINE_DT_MAX_US).contains(&us) {
        return Err(RdfError::Decode(format!(
            "0xE dateTime payload out of 0000..=9999 range: {id:#018x}"
        )));
    }
    Ok(us)
}

fn parse_strict_i64_in_range(lex: &str) -> Option<i64> {
    let b = lex.as_bytes();
    if b.is_empty() {
        return None;
    }
    if b == b"0" {
        return Some(0);
    }
    let (neg, digits) = if b[0] == b'-' {
        (true, &b[1..])
    } else {
        (false, b)
    };
    if digits.is_empty() || digits[0] < b'1' || digits[0] > b'9' {
        return None;
    }
    if !digits.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mag: u64 = core::str::from_utf8(digits).ok()?.parse().ok()?;
    if neg {
        if mag == (1u64 << 59) {
            Some(INLINE_SIGNED_MIN)
        } else if mag < (1u64 << 59) {
            Some(-(mag as i64))
        } else {
            None
        }
    } else if mag < (1u64 << 59) {
        Some(mag as i64)
    } else {
        None
    }
}

fn parse_strict_decimal_scaled(lex: &str) -> Option<i64> {
    let b = lex.as_bytes();
    let dot = b.iter().position(|&c| c == b'.')?;
    if dot + 1 >= b.len() || b[dot + 1..].contains(&b'.') {
        return None;
    }
    let int_part = &b[..dot];
    let frac_part = &b[dot + 1..];
    if frac_part.len() > 6 || !frac_part.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if frac_part != b"0" && *frac_part.last()? == b'0' {
        return None;
    }
    let (neg, int_digits) = if !int_part.is_empty() && int_part[0] == b'-' {
        (true, &int_part[1..])
    } else {
        (false, int_part)
    };
    if int_digits.is_empty() || !int_digits.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if int_digits != b"0" && int_digits[0] == b'0' {
        return None;
    }
    if neg && int_digits == b"0" && frac_part == b"0" {
        return None; // 严禁 "-0.0"
    }

    let whole: u64 = core::str::from_utf8(int_digits).ok()?.parse().ok()?;
    let mut frac_scaled = 0u64;
    let mut mult = 100_000u64;
    for &c in frac_part {
        frac_scaled += ((c - b'0') as u64) * mult;
        mult /= 10;
    }
    let mag = whole.checked_mul(1_000_000)?.checked_add(frac_scaled)?;
    if neg {
        if mag == (1u64 << 59) {
            Some(INLINE_SIGNED_MIN)
        } else if mag > 0 && mag < (1u64 << 59) {
            Some(-(mag as i64))
        } else {
            None
        }
    } else if mag < (1u64 << 59) {
        Some(mag as i64)
    } else {
        None
    }
}

fn parse_two_digits(b: &[u8]) -> Option<u32> {
    if b.len() < 2 || !b[0].is_ascii_digit() || !b[1].is_ascii_digit() {
        return None;
    }
    Some((b[0] - b'0') as u32 * 10 + (b[1] - b'0') as u32)
}

fn parse_strict_datetime_utc_us(lex: &str) -> Option<i64> {
    let b = lex.as_bytes();
    // 最小长度：YYYY-MM-DDTHH:MM:SSZ = 20B；最长 .ffffff 再加 7B = 27B
    if b.len() < 20 || b.len() > 27 || *b.last()? != b'Z' {
        return None;
    }
    if !b[..4].iter().all(|c| c.is_ascii_digit())
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = core::str::from_utf8(&b[..4]).ok()?.parse::<i32>().ok()?;
    let month = parse_two_digits(&b[5..7])?;
    let day = parse_two_digits(&b[8..10])?;
    let hour = parse_two_digits(&b[11..13])?;
    let minute = parse_two_digits(&b[14..16])?;
    let second = parse_two_digits(&b[17..19])?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut frac_us = 0i64;
    if b.len() > 20 {
        if b[19] != b'.' {
            return None;
        }
        let frac = &b[20..b.len() - 1];
        if frac.is_empty()
            || frac.len() > 6
            || !frac.iter().all(|c| c.is_ascii_digit())
            || *frac.last()? == b'0'
        {
            return None;
        }
        let mut mult = 100_000i64;
        for &c in frac {
            frac_us += ((c - b'0') as i64) * mult;
            mult /= 10;
        }
    }
    let days = days_from_civil(year, month, day);
    let sec_of_day = hour as i64 * 3_600 + minute as i64 * 60 + second as i64;
    let us = days * 86_400_000_000 + sec_of_day * 1_000_000 + frac_us;
    if !(INLINE_DT_MIN_US..=INLINE_DT_MAX_US).contains(&us) {
        return None;
    }
    Some(us)
}

/// 纯栈写回 5 类内联 `TermId` 的规范词法与对应 XSD datatype IRI（零堆分配，异常载荷返 `RdfError::Decode`）
pub fn write_canonical_inline_lexical(
    id: TermId,
    buf: &mut [u8; 32],
) -> Result<(&str, &'static str), RdfError> {
    match term_id_top_nibble(id) {
        INLINE_TAG_BOOLEAN => {
            let payload = id & MASK60;
            let bytes: &[u8] = match payload {
                0 => b"false",
                1 => b"true",
                _ => {
                    return Err(RdfError::Decode(format!(
                        "invalid 0xA boolean payload: {id:#018x}"
                    )));
                }
            };
            buf[..bytes.len()].copy_from_slice(bytes);
            let s = core::str::from_utf8(&buf[..bytes.len()])
                .map_err(|e| RdfError::Decode(e.to_string()))?;
            Ok((s, XSD_BOOLEAN))
        }
        INLINE_TAG_INTEGER => {
            let v = decode_inline_i64(id)
                .ok_or_else(|| RdfError::Decode(format!("invalid 0xB integer id: {id:#018x}")))?;
            let len = {
                let mut w = StackBuf::new(buf);
                if v < 0 {
                    w.push_byte(b'-')
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                }
                w.push_u64_decimal(v.unsigned_abs())
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.len
            };
            let s =
                core::str::from_utf8(&buf[..len]).map_err(|e| RdfError::Decode(e.to_string()))?;
            Ok((s, XSD_INTEGER))
        }
        INLINE_TAG_DECIMAL => {
            let scaled = decode_inline_decimal_scaled(id)
                .ok_or_else(|| RdfError::Decode(format!("invalid 0xC decimal id: {id:#018x}")))?;
            let mag = scaled.unsigned_abs();
            let whole = mag / 1_000_000;
            let frac = mag % 1_000_000;
            let len = {
                let mut w = StackBuf::new(buf);
                if scaled < 0 {
                    w.push_byte(b'-')
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                }
                w.push_u64_decimal(whole)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                if frac == 0 {
                    w.push_bytes(b".0")
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                } else {
                    w.push_byte(b'.')
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                    let mut frac_buf = [b'0'; 6];
                    let mut rem = frac;
                    for i in (0..6).rev() {
                        frac_buf[i] = b'0' + (rem % 10) as u8;
                        rem /= 10;
                    }
                    let mut end = 6usize;
                    while end > 1 && frac_buf[end - 1] == b'0' {
                        end -= 1;
                    }
                    w.push_bytes(&frac_buf[..end])
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                }
                w.len
            };
            let s =
                core::str::from_utf8(&buf[..len]).map_err(|e| RdfError::Decode(e.to_string()))?;
            Ok((s, XSD_DECIMAL))
        }
        INLINE_TAG_DOUBLE => {
            let v = decode_inline_f64(id)?;
            let len = write_canonical_double(v, buf)
                .ok_or_else(|| RdfError::Decode(format!("non-canonical 0xD value: {v}")))?
                .len();
            let s =
                core::str::from_utf8(&buf[..len]).map_err(|e| RdfError::Decode(e.to_string()))?;
            Ok((s, XSD_DOUBLE))
        }
        INLINE_TAG_DATETIME => {
            let us = decode_inline_datetime_us(id)?;
            let days = us.div_euclid(86_400_000_000);
            let rem_us = us.rem_euclid(86_400_000_000);
            let (year, month, day) = civil_from_days(days);
            let sec_of_day = (rem_us / 1_000_000) as u64;
            let frac = (rem_us % 1_000_000) as u64;
            let hh = sec_of_day / 3_600;
            let mm = (sec_of_day % 3_600) / 60;
            let ss = sec_of_day % 60;
            let len = {
                let mut w = StackBuf::new(buf);
                w.push_fixed_digits(year as u64, 4)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_byte(b'-')
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_fixed_digits(month as u64, 2)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_byte(b'-')
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_fixed_digits(day as u64, 2)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_byte(b'T')
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_fixed_digits(hh, 2)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_byte(b':')
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_fixed_digits(mm, 2)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_byte(b':')
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.push_fixed_digits(ss, 2)
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                if frac > 0 {
                    w.push_byte(b'.')
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                    let mut frac_buf = [b'0'; 6];
                    let mut r = frac;
                    for i in (0..6).rev() {
                        frac_buf[i] = b'0' + (r % 10) as u8;
                        r /= 10;
                    }
                    let mut end = 6usize;
                    while end > 1 && frac_buf[end - 1] == b'0' {
                        end -= 1;
                    }
                    w.push_bytes(&frac_buf[..end])
                        .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                }
                w.push_byte(b'Z')
                    .map_err(|_| RdfError::Decode("buffer overflow".into()))?;
                w.len
            };
            let s =
                core::str::from_utf8(&buf[..len]).map_err(|e| RdfError::Decode(e.to_string()))?;
            Ok((s, XSD_DATETIME))
        }
        other => Err(RdfError::Decode(format!(
            "term id {id:#018x} nibble {other:#x} is not inline scalar"
        ))),
    }
}

/// 严格词法门 + 通用双射断言编码：仅当 `canonical_bytes(decode(id)) == original_lexical` 时返回 `Some(id)`（零堆）
pub fn encode_inline_literal(lex: &str, datatype_iri: &str) -> Option<TermId> {
    let candidate = match datatype_iri {
        XSD_BOOLEAN => match lex {
            "false" => INLINE_BOOL_FALSE_ID,
            "true" => INLINE_BOOL_TRUE_ID,
            _ => return None,
        },
        XSD_INTEGER => {
            let v = parse_strict_i64_in_range(lex)?;
            encode_inline_i64(v)?
        }
        XSD_DECIMAL => {
            let scaled = parse_strict_decimal_scaled(lex)?;
            encode_inline_decimal_scaled(scaled)?
        }
        XSD_DOUBLE => {
            let b = lex.as_bytes();
            if b.is_empty() || b.iter().any(|c| c.is_ascii_whitespace()) {
                return None;
            }
            let v: f64 = lex.parse().ok()?;
            encode_inline_f64(v)?
        }
        XSD_DATETIME => {
            let us = parse_strict_datetime_utc_us(lex)?;
            encode_inline_datetime_us(us)?
        }
        _ => return None,
    };
    // 统一四重契约双射守卫：零堆栈缓冲逆解码词法必须逐字节等于原输入词法
    let mut buf = [0u8; 32];
    let (canonical, dt) = write_canonical_inline_lexical(candidate, &mut buf).ok()?;
    if dt == datatype_iri && canonical == lex {
        Some(candidate)
    } else {
        None
    }
}

/// 将无语言、无方向的规范字面量编码为 64-bit 内联 `TermId`（否则返回 `None` 走词典）
#[inline]
pub fn encode_inline_term_id(term: &Term) -> Option<TermId> {
    let Term::Literal(lit) = term else {
        return None;
    };
    if lit.lang.is_some() || lit.dir.is_some() {
        return None;
    }
    let dt = lit.datatype.as_ref()?;
    encode_inline_literal(&lit.lexical, &dt.0)
}

/// 判断给定 `Term` 是否为规范内联标量（`v7` `validate_dict_entry` 禁入词典的唯一判定基准）
#[inline]
pub fn is_canonical_inline_scalar(term: &Term) -> bool {
    encode_inline_term_id(term).is_some()
}

/// 将 64-bit 内联 `TermId` 无损还原为 `Term::Literal`（非法或保留载荷返回 `RdfError::Decode`）
pub fn decode_inline_term_id(id: TermId) -> Result<Term, RdfError> {
    let mut buf = [0u8; 32];
    let (lex, dt) = write_canonical_inline_lexical(id, &mut buf)?;
    Ok(Term::Literal(Literal {
        lexical: lex.to_owned(),
        datatype: Some(NamedNode(dt.to_owned())),
        lang: None,
        dir: None,
    }))
}
