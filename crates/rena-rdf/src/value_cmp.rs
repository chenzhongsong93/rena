//! compare-only 值空间数值比较（批 R T6-B3，Debt #15③ 清偿，ADR-R11）。
//!
//! 四层精确数值比较：**Int(i128) 内联 / Big(BigInt) 超界 / Dec(精确定点) /
//! Float(f64)** + 批 T 扩臂 **Rat（owl:rational/owl:real 有理词法，ADR-T2，
//! Debt #16①）**——只比较无算术（rena-sparql 四层算术塔不动，职责分离；
//! 首批消费方 = rena-shacl range 约束面 + 批 T rena-owl dt-* 面，
//! 旧「超 i128 / 跨亚族 → f64 回落」精度失真面关闭）。
//!
//! 数值格提升（XML Schema 数值亚族 + OWL 有理族）：Int/Big/Dec/Rat 两两 →
//! 统一有理精确比较（Int/Big = scale 0 的 Dec；Dec = 分母 10^k 的 Rat）；
//! 任一涉 Float → f64 比较（NaN → None 不可比，调用侧按违例/错误回落——
//! rena-shacl C2 口径；Rat × Float 同走 f64 与既定塔口径一致）。
//!
//! num-bigint 0.4.8 钉版直依（ADR-Q2-2 例外延展——rena-rdf 基础层同授权，
//! 版本钉死防浮动）。

use num_bigint::BigInt;
use std::cmp::Ordering;

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";

/// 数值词法解析产物（compare-only 四层 + 批 T 有理臂）
#[derive(Debug, Clone, PartialEq)]
pub enum NumLex {
    /// 整数族（含派生）i128 内联
    Int(i128),
    /// 超 i128 整数（BigInt 精确——旧 f64 回落失真面关闭）
    Big(BigInt),
    /// decimal 精确定点：值 = ±digits × 10^-scale（digits 非负）
    Dec {
        neg: bool,
        digits: BigInt,
        scale: u32,
    },
    /// float/double 双精（NaN 不可比 → 比较面 None）
    Float(f64),
    /// 有理数精确比（owl:rational/owl:real 有理词法，批 T ADR-T2）：
    /// 值 = num/den；构造期归一（den > 0 且 gcd(|num|, den) = 1）
    Rat { num: BigInt, den: BigInt },
}

/// 整数族 datatype 判定（xsd:integer + 派生 13 型；rena-shacl range.rs 同名单源化）
pub fn is_integer_family(dt: &str) -> bool {
    matches!(
        dt.strip_prefix(XSD),
        Some("integer")
            | Some("long")
            | Some("int")
            | Some("short")
            | Some("byte")
            | Some("nonNegativeInteger")
            | Some("nonPositiveInteger")
            | Some("positiveInteger")
            | Some("negativeInteger")
            | Some("unsignedLong")
            | Some("unsignedInt")
            | Some("unsignedShort")
            | Some("unsignedByte")
    )
}

/// decimal 族 datatype 判定
pub fn is_decimal_family(dt: &str) -> bool {
    dt.strip_prefix(XSD) == Some("decimal")
}

/// float/double 族 datatype 判定
pub fn is_float_family(dt: &str) -> bool {
    matches!(dt.strip_prefix(XSD), Some("float") | Some("double"))
}

/// 数值族总判定（integer/decimal/float/double 三亚族 + owl 有理族）
pub fn is_numeric_family(dt: &str) -> bool {
    is_integer_family(dt) || is_decimal_family(dt) || is_float_family(dt) || is_rational_family(dt)
}

/// owl 有理族 datatype 判定（owl:real/owl:rational——OWL 2 RL Table 8 数值塔顶，
/// 批 T ADR-T2 Debt #16①/④）
pub fn is_rational_family(dt: &str) -> bool {
    matches!(dt.strip_prefix(OWL), Some("real") | Some("rational"))
}

/// BigInt gcd（欧几里得；num-integer 不引新直依，本函数自足）
fn gcd_big(mut a: BigInt, mut b: BigInt) -> BigInt {
    use num_traits::Zero;
    while !b.is_zero() {
        let r = &a % &b;
        a = b;
        b = r;
    }
    a
}

/// 有理词法解析（OWL 2 §4.1 owl:rational 词法 = 可选符号分子 `/` 无符号分母，
/// 分母非零；归一：gcd 约分 + 分母恒正）。"n/0" → None（ill-typed 面）
fn parse_rational_lex(lex: &str) -> Option<NumLex> {
    use num_traits::{Signed, Zero};
    let (num_s, den_s) = lex.split_once('/')?;
    let num: BigInt = num_s.parse().ok()?;
    if den_s.is_empty() || !den_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let den: BigInt = den_s.parse().ok()?;
    if den.is_zero() {
        return None;
    }
    let g = gcd_big(num.clone().abs(), den.clone());
    let g = if g.is_zero() { BigInt::from(1) } else { g };
    Some(NumLex::Rat {
        num: num / &g,
        den: den / &g,
    })
}

/// decimal 词法解析（XML Schema decimal 词法子集：可选符号 + 数字 + 可选小数点；
/// 尾随零保留于 scale——比较时对齐，值等不受书写形态扰）
fn parse_decimal_lex(lex: &str) -> Option<(bool, BigInt, u32)> {
    let (neg, rest) = match lex.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, lex.strip_prefix('+').unwrap_or(lex)),
    };
    if rest.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, f),
        None => (rest, ""),
    };
    // 至少一段有数字；两段皆可空其一（".5"/"1." 合法）
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits_str = format!("{int_part}{frac_part}");
    let digits = digits_str.parse::<BigInt>().ok()?;
    Some((neg, digits, frac_part.len() as u32))
}

/// 数值词法解析入口（dt 族分派）：非法词法 → None（ill-typed 判定消费面）
pub fn parse_numeric(dt: &str, lex: &str) -> Option<NumLex> {
    if is_integer_family(dt) {
        // 整数词法：可选符号 + 全数字（i128 内联优先，超界升 Big）
        let body = lex
            .strip_prefix('-')
            .or_else(|| lex.strip_prefix('+'))
            .unwrap_or(lex);
        if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if let Ok(v) = lex.parse::<i128>() {
            return Some(NumLex::Int(v));
        }
        return lex.parse::<BigInt>().ok().map(NumLex::Big);
    }
    if is_decimal_family(dt) {
        let (neg, digits, scale) = parse_decimal_lex(lex)?;
        return Some(NumLex::Dec { neg, digits, scale });
    }
    if is_float_family(dt) {
        return lex.parse::<f64>().ok().map(NumLex::Float);
    }
    match dt.strip_prefix(OWL) {
        Some("rational") => return parse_rational_lex(lex),
        // owl:real 词法 = decimal 词法 ∪ 有理词法（OWL 2 §4.1）——
        // 含 '/' 走有理，否则按 decimal 精确定点（不引 float 通道，精确保持）
        Some("real") => {
            return if lex.contains('/') {
                parse_rational_lex(lex)
            } else {
                let (neg, digits, scale) = parse_decimal_lex(lex)?;
                Some(NumLex::Dec { neg, digits, scale })
            };
        }
        _ => {}
    }
    None
}

/// SPARQL §17.2.2 EBV 数值臂（批 S2 T2，ADR-S2-2——SRL FILTER/三值逻辑消费面，
/// rena-owl 不直依 num-bigint 的零判定单源）：零 → false；NaN → false；其余
/// 可解析数值 → true；词法不可解析 → None（EBV 错误位）。
pub fn ebv_numeric(dt: &str, lex: &str) -> Option<bool> {
    match parse_numeric(dt, lex)? {
        NumLex::Int(i) => Some(i != 0),
        // Dec 零值符号归一（-0.0 = 0.0——digits==0 即零，与 cmp_dec 同口径）
        NumLex::Big(b) => Some(b != BigInt::from(0)),
        NumLex::Dec { digits, .. } => Some(digits != BigInt::from(0)),
        NumLex::Float(f) => Some(f != 0.0 && !f.is_nan()),
        NumLex::Rat { num, .. } => Some(num != BigInt::from(0)),
    }
}

/// Dec 对齐比较：a.digits×10^(b.scale) vs b.digits×10^(a.scale)（BigInt 精确）
fn cmp_dec((an, ad, asc): (bool, &BigInt, u32), (bn, bd, bsc): (bool, &BigInt, u32)) -> Ordering {
    // 零值符号归一（-0.0 = 0.0）
    let az = *ad == BigInt::from(0);
    let bz = *bd == BigInt::from(0);
    match (az, bz) {
        (true, true) => return Ordering::Equal,
        (true, false) => {
            return if bn {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, true) => {
            return if an {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, false) => {}
    }
    match (an, bn) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }
    let aligned_a = ad * BigInt::from(10u32).pow(bsc);
    let aligned_b = bd * BigInt::from(10u32).pow(asc);
    let ord = aligned_a.cmp(&aligned_b);
    if an {
        ord.reverse()
    } else {
        ord
    }
}

/// 转定点（Int/Big → scale 0 Dec 形态）
fn as_dec(n: &NumLex) -> Option<(bool, BigInt, u32)> {
    match n {
        NumLex::Int(v) => Some((*v < 0, BigInt::from(v.unsigned_abs()), 0)),
        NumLex::Big(v) => Some((
            v.sign() == num_bigint::Sign::Minus,
            v.magnitude().clone().into(),
            0,
        )),
        NumLex::Dec { neg, digits, scale } => Some((*neg, digits.clone(), *scale)),
        NumLex::Float(_) | NumLex::Rat { .. } => None,
    }
}

/// 转有理（Int/Big/Dec/Rat → (分子, 分母) 带号精确形态；Float → None）
/// Dec{neg,digits,scale} = ±digits / 10^scale；Rat 已归一直取。
fn as_rat(n: &NumLex) -> Option<(BigInt, BigInt)> {
    match n {
        NumLex::Int(v) => Some((BigInt::from(*v), BigInt::from(1))),
        NumLex::Big(v) => Some((v.clone(), BigInt::from(1))),
        NumLex::Dec { neg, digits, scale } => {
            let num = if *neg {
                -digits.clone()
            } else {
                digits.clone()
            };
            Some((num, BigInt::from(10u32).pow(*scale)))
        }
        NumLex::Rat { num, den } => Some((num.clone(), den.clone())),
        NumLex::Float(_) => None,
    }
}

/// 有理精确比较：a.num×b.den vs b.num×a.den（BigInt 交叉乘，分母恒正）
fn cmp_rat(a: &(BigInt, BigInt), b: &(BigInt, BigInt)) -> Ordering {
    ((&a.0) * (&b.1)).cmp(&((&b.0) * (&a.1)))
}

/// 四层数值比较：Int/Big/Dec 两两 → 定点精确；涉 Rat（非 Float）→ 有理精确；
/// 涉 Float → f64（NaN → None）
pub fn compare_numeric(a: &NumLex, b: &NumLex) -> Option<Ordering> {
    if matches!(a, NumLex::Rat { .. }) || matches!(b, NumLex::Rat { .. }) {
        if let (Some(ra), Some(rb)) = (as_rat(a), as_rat(b)) {
            return Some(cmp_rat(&ra, &rb));
        }
        // 一侧 Float：与既定塔口径一致回落 f64
    } else if let (Some(da), Some(db)) = (as_dec(a), as_dec(b)) {
        return Some(cmp_dec((da.0, &da.1, da.2), (db.0, &db.1, db.2)));
    }
    let fa = to_f64(a)?;
    let fb = to_f64(b)?;
    fa.partial_cmp(&fb)
}

fn to_f64(n: &NumLex) -> Option<f64> {
    match n {
        NumLex::Int(v) => Some(*v as f64),
        NumLex::Big(v) => {
            use num_traits::ToPrimitive;
            v.to_f64()
        }
        NumLex::Dec { neg, digits, scale } => {
            use num_traits::ToPrimitive;
            let mag = digits.to_f64()?;
            let v = mag / 10f64.powi(*scale as i32);
            Some(if *neg { -v } else { v })
        }
        NumLex::Rat { num, den } => {
            use num_traits::ToPrimitive;
            let n = num.to_f64()?;
            let d = den.to_f64()?;
            Some(n / d)
        }
        NumLex::Float(v) => Some(*v),
    }
}

/// 派生整数类型值域判定（byte/short/int/long/unsignedLong 等 12 型上下界 +
/// nonNegative 等符号界；xsd:integer 等无界型恒 true）。BigInt 精确——超 i128
/// 大数按值域精确判定（Debt #15③ 残余面关闭）。非整数解析产物 → false
/// fail-closed（调用面为 integer 族 dt + parse_numeric 产物，恒 Int/Big）。
pub fn int_range_ok(dt: &str, v: &NumLex) -> bool {
    let v: BigInt = match v {
        NumLex::Int(x) => BigInt::from(*x),
        NumLex::Big(x) => x.clone(),
        _ => return false,
    };
    fn big<T: Into<BigInt>>(x: T) -> BigInt {
        x.into()
    }
    match dt.strip_prefix(XSD) {
        Some("byte") => big(i8::MIN) <= v && v <= big(i8::MAX),
        Some("short") => big(i16::MIN) <= v && v <= big(i16::MAX),
        Some("int") => big(i32::MIN) <= v && v <= big(i32::MAX),
        Some("long") => big(i64::MIN) <= v && v <= big(i64::MAX),
        Some("unsignedByte") => big(0u8) <= v && v <= big(u8::MAX),
        Some("unsignedShort") => big(0u16) <= v && v <= big(u16::MAX),
        Some("unsignedInt") => big(0u32) <= v && v <= big(u32::MAX),
        Some("unsignedLong") => big(0u64) <= v && v <= big(u64::MAX),
        Some("nonNegativeInteger") => v >= big(0),
        Some("nonPositiveInteger") => v <= big(0),
        Some("positiveInteger") => v >= big(1),
        Some("negativeInteger") => v <= big(-1),
        _ => true,
    }
}

/// 便捷入口：datatype + 词法双参直比（rena-shacl range 面消费形态）。
/// 任一词法非法/非数值族 → None（ill-typed/跨族不可比，调用侧口径）
pub fn compare_numeric_lex(da: &str, la: &str, db: &str, lb: &str) -> Option<Ordering> {
    let a = parse_numeric(da, la)?;
    let b = parse_numeric(db, lb)?;
    compare_numeric(&a, &b)
}

/// 数值词法 → 值空间规范键（批 U2，ADR-U2-2，Debt #17② 值空间归一臂单源）。
/// 多重集/集合比较消费形态——compare_numeric 是逐对比较，集合去重/差集需 Eq+Hash
/// 键；本函数产出**值等则键等**的规范串：
/// - Int/Big 直取（`I…`/`B…`）；
/// - Dec 消尾随零（digits 末位 0 迭代除 10、scale 递减——"1.0"(10,1) 与
///   "1.00"(100,2) 同归 `Dfalse:1:0`；零值符号归一 -0.0 ≡ 0.0）；
/// - Rat 已约分直取（`Rnum/den`）；
/// - Float 转 f64 位键（`F<bits>`；-0.0 ≡ 0.0 位归一；NaN 不自等——携原词法
///   `FNaN:<lexical>` 防假等）。
///
/// 词法非法/非数值族 → None。
pub fn numeric_value_key(dt: &str, lex: &str) -> Option<String> {
    let n = parse_numeric(dt, lex)?;
    Some(match n {
        NumLex::Int(v) => format!("I{v}"),
        NumLex::Big(b) => format!("B{b}"),
        NumLex::Dec { neg, digits, scale } => {
            let mut d = digits;
            let mut s = scale;
            let ten = BigInt::from(10u32);
            let zero = BigInt::from(0u32);
            while s > 0 && (&d % &ten) == zero {
                d /= &ten;
                s -= 1;
            }
            // 零值符号归一（-0.0 ≡ 0.0——cmp_dec 同口径）
            let neg = if d == zero { false } else { neg };
            format!("D{neg}:{d}:{s}")
        }
        NumLex::Float(f) => {
            if f.is_nan() {
                format!("FNaN:{lex}")
            } else {
                // -0.0 ≡ 0.0 位归一（f64 比较语义 -0.0 == 0.0）
                let f = if f == 0.0 { 0.0 } else { f };
                format!("F{}", f.to_bits())
            }
        }
        NumLex::Rat { num, den } => format!("R{num}/{den}"),
    })
}
