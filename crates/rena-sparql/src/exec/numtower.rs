//! 批 Q2 T2（Debt #64，ADR-Q2-2）：BigInt 无界塔 + decimal 查询侧精确塔。
//!
//! 四层承载：`i128`（快层）→ `BigInt`（无界整数）→ `Decimal`（精确定点，
//! `{ mant: BigInt, scale: u32 }`，值 = mant × 10^-scale）→ `f64`（double/float 族
//! 语义保持）。整数族溢出透明晋升 BigInt；decimal 族全程精确；涉 double/float
//! 降 f64（钉档披露）。
//!
//! 除法口径：可除尽精确（尾随零修剪）；不可除尽扩至 [`DIV_SCALE`]=34 位 half-even
//! （XPath F&O impl-defined 自由度，钉死于此）。

use num_bigint::BigInt;
use num_traits::{One, Signed, Zero};

/// decimal 除法/Avg 的最大小数位（不可除尽时 half-even 舍入到该位）
pub const DIV_SCALE: u32 = 34;

/// 精确定点小数：value = mant × 10^-scale（scale ≤ 输入词法位或 DIV_SCALE）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decimal {
    pub mant: BigInt,
    pub scale: u32,
}

/// 合法 xsd:decimal 词法：`[+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+)`（无指数——
/// 与 physical.rs is_decimal_lexical 同文法，cast-decimal.srx s03/s07/s10 锚）
pub fn is_decimal_lexical(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    match s.split_once('.') {
        Some((a, b)) => {
            let a_ok = a.chars().all(|c| c.is_ascii_digit());
            let b_ok = b.chars().all(|c| c.is_ascii_digit());
            a_ok && b_ok && !(a.is_empty() && b.is_empty())
        }
        None => s.chars().all(|c| c.is_ascii_digit()),
    }
}

/// 合法 xsd:integer 词法：`[+-]?[0-9]+`（调用侧先做 ws-collapse trim；
/// XSD whiteSpace=collapse 语义由 trim 承担）
pub fn is_integer_lexical(s: &str) -> bool {
    let d = s.strip_prefix(['+', '-']).unwrap_or(s);
    !d.is_empty() && d.chars().all(|c| c.is_ascii_digit())
}

fn pow10(n: u32) -> BigInt {
    BigInt::from(10u32).pow(n)
}

impl Decimal {
    /// 严格词法解析（调用侧须先过 is_decimal_lexical；此处返回 None 为防御）
    pub fn parse(lex: &str) -> Option<Decimal> {
        if !is_decimal_lexical(lex) {
            return None;
        }
        let (neg, body) = match lex.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, lex.strip_prefix('+').unwrap_or(lex)),
        };
        let (int_part, frac_part) = match body.split_once('.') {
            Some((a, b)) => (a, b),
            None => (body, ""),
        };
        let digits = format!("{int_part}{frac_part}");
        let digits = digits.trim_start_matches('0');
        let mant_abs: BigInt = if digits.is_empty() {
            BigInt::zero()
        } else {
            digits.parse().ok()?
        };
        let mant = if neg { -mant_abs } else { mant_abs };
        Some(Decimal {
            mant,
            scale: frac_part.len() as u32,
        })
    }

    pub fn from_bigint(v: BigInt) -> Decimal {
        Decimal { mant: v, scale: 0 }
    }

    pub fn is_zero(&self) -> bool {
        self.mant.is_zero()
    }

    /// 规范词法（算术/比较结果口径 = fmt_decimal 形态）：小数尾随零修剪；
    /// 整数值补 ".0"
    pub fn to_lexical(&self) -> String {
        let (mant, scale) = self.trimmed();
        let neg = mant.is_negative();
        let digits = mant.abs().to_string();
        let body = if scale == 0 {
            format!("{digits}.0")
        } else {
            let dlen = digits.len();
            let slen = scale as usize;
            if slen >= dlen {
                format!("0.{}{}", "0".repeat(slen - dlen), digits)
            } else {
                format!("{}.{}", &digits[..dlen - slen], &digits[dlen - slen..])
            }
        };
        format!("{}{}", if neg { "-" } else { "" }, body)
    }

    /// 函数结果口径（fmt_num 形态）：整数值不带小数点（CEIL/FLOOR/ROUND 用）
    pub fn to_lexical_fn(&self) -> String {
        let (mant, scale) = self.trimmed();
        if scale == 0 {
            mant.to_string()
        } else {
            self.to_lexical()
        }
    }

    /// 尾随零修剪（10 整除迭代；返回新值）。mant=0 亦须修剪到 scale=0——
    /// 否则 "0.0"/"0.000" 规范词法漏修成原样（cast-string n04 锚：xsd:string
    /// (0.0^^xsd:decimal) = "0"，批 Q2 T7 门禁回归实证）
    fn trimmed(&self) -> (BigInt, u32) {
        let mut mant = self.mant.clone();
        let mut scale = self.scale;
        let ten = BigInt::from(10u32);
        while scale > 0 && (&mant % &ten).is_zero() {
            mant /= &ten;
            scale -= 1;
        }
        (mant, scale)
    }

    /// scale 对齐比较（精确）
    pub fn cmp_dec(&self, other: &Decimal) -> std::cmp::Ordering {
        match self.scale.cmp(&other.scale) {
            std::cmp::Ordering::Equal => self.mant.cmp(&other.mant),
            std::cmp::Ordering::Less => {
                ((&self.mant) * pow10(other.scale - self.scale)).cmp(&other.mant)
            }
            std::cmp::Ordering::Greater => self
                .mant
                .cmp(&(&other.mant * pow10(self.scale - other.scale))),
        }
    }

    pub fn add(&self, o: &Decimal) -> Decimal {
        let (a, b, s) = align(self, o);
        Decimal {
            mant: a + b,
            scale: s,
        }
    }

    pub fn sub(&self, o: &Decimal) -> Decimal {
        let (a, b, s) = align(self, o);
        Decimal {
            mant: a - b,
            scale: s,
        }
    }

    pub fn mul(&self, o: &Decimal) -> Decimal {
        Decimal {
            mant: &self.mant * &o.mant,
            scale: self.scale + o.scale,
        }
    }

    /// 精确除法：None = 除零；可除尽 → 精确（尾随零由输出层修剪）；
    /// 不可除尽 → 扩至 DIV_SCALE 位 half-even 舍入（绝对值域计算——
    /// BigInt div_rem 向零截断，符号最后统一施加）
    pub fn div(&self, o: &Decimal) -> Option<Decimal> {
        if o.mant.is_zero() {
            return None;
        }
        // value = (a.mant × 10^o.scale) / (o.mant × 10^a.scale)
        let num = &self.mant * pow10(o.scale);
        let den = &o.mant * pow10(self.scale);
        let neg = num.sign() != den.sign() && !num.is_zero();
        let n_abs = num.abs();
        let d_abs = den.abs();
        // 先试除尽：分子扩到分母整除为止（上限 DIV_SCALE）
        for extra in 0..=DIV_SCALE {
            let n = &n_abs * pow10(extra);
            let q = &n / &d_abs;
            let r = &n - &q * &d_abs;
            if r.is_zero() {
                return Some(Decimal {
                    mant: if neg { -q } else { q },
                    scale: extra,
                });
            }
        }
        // 不可除尽：DIV_SCALE 位 half-even
        let n = n_abs * pow10(DIV_SCALE);
        let q = &n / &d_abs;
        let r = &n - &q * &d_abs;
        let two_r = &r * BigInt::from(2u32);
        let round_up = match two_r.cmp(&d_abs) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => !(&q % BigInt::from(2u32)).is_zero(), // half-even
        };
        let q = if round_up { q + BigInt::one() } else { q };
        Some(Decimal {
            mant: if neg { -q } else { q },
            scale: DIV_SCALE,
        })
    }

    /// 向零截断为整数（cast decimal→integer 口径）
    pub fn trunc_int(&self) -> BigInt {
        &self.mant / pow10(self.scale) // BigInt 除法即向零截断
    }

    /// CEIL：≥0 向 +∞；<0 向 +∞（即 -2.5 → -2）
    pub fn ceil(&self) -> Decimal {
        let t = self.trunc_int();
        let frac_pos =
            self.cmp_dec(&Decimal::from_bigint(t.clone())) == std::cmp::Ordering::Greater;
        Decimal::from_bigint(if frac_pos { t + BigInt::one() } else { t })
    }

    /// FLOOR：向 -∞（-2.5 → -3）
    pub fn floor(&self) -> Decimal {
        let t = self.trunc_int();
        let frac_neg = self.cmp_dec(&Decimal::from_bigint(t.clone())) == std::cmp::Ordering::Less;
        Decimal::from_bigint(if frac_neg { t - BigInt::one() } else { t })
    }

    /// ROUND half-up（XPath fn:round 既有口径：小数部 ≥0.5 向 +∞ 进位——
    /// -2.5 → -2；与 physical.rs round_xpath 同规则）
    pub fn round(&self) -> Decimal {
        let f = self.floor();
        let diff = self.sub(&f);
        let half = Decimal {
            mant: BigInt::from(5u32),
            scale: 1,
        };
        if diff.cmp_dec(&half) != std::cmp::Ordering::Less {
            Decimal::from_bigint(f.trunc_int() + BigInt::one())
        } else {
            f
        }
    }

    pub fn abs_dec(&self) -> Decimal {
        Decimal {
            mant: self.mant.abs(),
            scale: self.scale,
        }
    }

    /// f64 近似取用（double 混合/输出降级通道——精度丢失钉档披露）
    pub fn as_f64(&self) -> f64 {
        let m: f64 = self.mant.to_string().parse().unwrap_or(f64::NAN);
        m / 10f64.powi(self.scale as i32)
    }
}

/// scale 对齐：(a_mant_aligned, b_mant_aligned, common_scale)
fn align(a: &Decimal, b: &Decimal) -> (BigInt, BigInt, u32) {
    let s = a.scale.max(b.scale);
    let am = &a.mant * pow10(s - a.scale);
    let bm = &b.mant * pow10(s - b.scale);
    (am, bm, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_parse_and_lexical() {
        let d = Decimal::parse("0.1").unwrap();
        assert_eq!(d.to_lexical(), "0.1");
        let d = Decimal::parse("42").unwrap();
        assert_eq!(d.to_lexical(), "42.0");
        let d = Decimal::parse("-2.500").unwrap();
        assert_eq!(d.to_lexical(), "-2.5");
        let d = Decimal::parse(".5").unwrap();
        assert_eq!(d.to_lexical(), "0.5");
        assert!(Decimal::parse("1e3").is_none());
        assert!(Decimal::parse(".").is_none());
    }

    #[test]
    fn decimal_arith() {
        let a = Decimal::parse("0.1").unwrap();
        let b = Decimal::parse("0.2").unwrap();
        assert_eq!(a.add(&b).to_lexical(), "0.3");
        assert_eq!(
            Decimal::parse("1.005")
                .unwrap()
                .mul(&Decimal::from_bigint(BigInt::from(1000u32)))
                .to_lexical(),
            "1005.0"
        );
        assert_eq!(
            Decimal::parse("1.000")
                .unwrap()
                .sub(&Decimal::parse("0.001").unwrap())
                .to_lexical(),
            "0.999"
        );
        // 除法：除尽 / 除零 / 不可除尽
        assert_eq!(
            Decimal::parse("10")
                .unwrap()
                .div(&Decimal::parse("4").unwrap())
                .unwrap()
                .to_lexical(),
            "2.5"
        );
        assert!(Decimal::parse("1")
            .unwrap()
            .div(&Decimal::parse("0").unwrap())
            .is_none());
        assert_eq!(
            Decimal::parse("1")
                .unwrap()
                .div(&Decimal::parse("3").unwrap())
                .unwrap()
                .to_lexical(),
            "0.3333333333333333333333333333333333"
        );
    }

    #[test]
    fn decimal_cmp_and_math() {
        let a = Decimal::parse("1.00000000000000001").unwrap();
        let b = Decimal::parse("1.00000000000000002").unwrap();
        assert_eq!(a.cmp_dec(&b), std::cmp::Ordering::Less);
        assert_eq!(Decimal::parse("2.5").unwrap().ceil().to_lexical_fn(), "3");
        assert_eq!(Decimal::parse("2.5").unwrap().floor().to_lexical_fn(), "2");
        assert_eq!(Decimal::parse("2.5").unwrap().round().to_lexical_fn(), "3");
        assert_eq!(
            Decimal::parse("-2.5").unwrap().round().to_lexical_fn(),
            "-2"
        );
        assert_eq!(Decimal::parse("-2.5").unwrap().ceil().to_lexical_fn(), "-2");
        assert_eq!(
            Decimal::parse("-2.5").unwrap().floor().to_lexical_fn(),
            "-3"
        );
        assert_eq!(Decimal::parse("7.0").unwrap().ceil().to_lexical_fn(), "7");
        assert_eq!(
            Decimal::parse("-2.7").unwrap().trunc_int().to_string(),
            "-2"
        );
    }

    // 覆盖:SPQ-158b 单元面——零值尾随零修剪（cast-string n04 回归锚）：
    // trimmed() 对 mant=0 不得跳修，to_lexical_fn("0.0"/"0.000") = "0"
    #[test]
    fn decimal_zero_trimmed_to_scale_zero() {
        assert_eq!(Decimal::parse("0.0").unwrap().to_lexical_fn(), "0");
        assert_eq!(Decimal::parse("0.000").unwrap().to_lexical_fn(), "0");
        assert_eq!(Decimal::parse("-0.00").unwrap().to_lexical_fn(), "0");
        // 非零修剪面不回摆
        assert_eq!(Decimal::parse("2.50").unwrap().to_lexical_fn(), "2.5");
        assert_eq!(Decimal::parse("10.10").unwrap().to_lexical_fn(), "10.1");
    }
}
