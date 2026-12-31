//! Exact numeric DATA with requested-layout admission. No Scope or old AST.
use crate::admitted_term81_candidate::{Literal, NamedNode, Term};
use crate::parse_admission81_candidate::{
    check_on, format_on, reserve_vec_on, text_on, ParseAdmission, ParseFailure, ParseResult,
};
use std::cmp::Ordering;

const BASE: u32 = 1_000_000_000;
pub const DIV_SCALE: u32 = 34;
pub const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
pub const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
pub const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
pub const XSD_FLOAT: &str = "http://www.w3.org/2001/XMLSchema#float";

#[derive(Debug)]
pub enum NumericFailure<E> {
    Admission(ParseFailure<E>),
    Value(&'static str),
}
impl<E> From<ParseFailure<E>> for NumericFailure<E> {
    fn from(v: ParseFailure<E>) -> Self {
        Self::Admission(v)
    }
}
pub type NumericResult<T, A> = Result<T, NumericFailure<<A as ParseAdmission>::Error>>;

#[derive(Debug)]
pub struct Integer {
    negative: bool,
    limbs: Vec<u32>,
}
impl Integer {
    fn zero() -> Self {
        Self {
            negative: false,
            limbs: Vec::new(),
        }
    }
    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }
    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        if self.is_zero() {
            self.negative = false;
        }
    }
    fn buffer_on<A: ParseAdmission>(a: &A, n: usize) -> ParseResult<Vec<u32>, A> {
        let mut out = Vec::new();
        reserve_vec_on(a, &mut out, n)?;
        for _ in 0..n {
            check_on(a)?;
            out.push(0);
        }
        Ok(out)
    }
    fn parse_on<A: ParseAdmission>(a: &A, raw: &str) -> ParseResult<Self, A> {
        check_on(a)?;
        let negative = raw.starts_with('-');
        let digits = raw
            .strip_prefix(['+', '-'])
            .unwrap_or(raw)
            .trim_start_matches('0');
        if digits.is_empty() {
            return Ok(Self::zero());
        }
        let n = digits
            .len()
            .checked_add(8)
            .ok_or(ParseFailure::LayoutOverflow)?
            / 9;
        let mut limbs = Self::buffer_on(a, n)?;
        let mut end = digits.len();
        for slot in &mut limbs {
            check_on(a)?;
            let start = end.saturating_sub(9);
            let mut value = 0u32;
            for byte in digits.as_bytes()[start..end].iter().copied() {
                check_on(a)?;
                value = value * 10 + u32::from(byte - b'0');
            }
            *slot = value;
            end = start;
        }
        Ok(Self { negative, limbs })
    }
    fn copy_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        let mut limbs = Self::buffer_on(a, self.limbs.len())?;
        for (to, from) in limbs.iter_mut().zip(&self.limbs) {
            check_on(a)?;
            *to = *from;
        }
        Ok(Self {
            negative: self.negative,
            limbs,
        })
    }
    fn cmp_abs(&self, other: &Self) -> Ordering {
        self.limbs
            .len()
            .cmp(&other.limbs.len())
            .then_with(|| self.limbs.iter().rev().cmp(other.limbs.iter().rev()))
    }
    fn cmp_signed(&self, other: &Self) -> Ordering {
        match (self.negative, other.negative) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (true, true) => other.cmp_abs(self),
            (false, false) => self.cmp_abs(other),
        }
    }
    fn add_abs_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Self, A> {
        let n = self.limbs.len().max(other.limbs.len());
        let mut out = Self {
            negative: false,
            limbs: Self::buffer_on(a, n.checked_add(1).ok_or(ParseFailure::LayoutOverflow)?)?,
        };
        let mut carry = 0u64;
        for i in 0..n {
            check_on(a)?;
            let sum = u64::from(*self.limbs.get(i).unwrap_or(&0))
                + u64::from(*other.limbs.get(i).unwrap_or(&0))
                + carry;
            out.limbs[i] = (sum % u64::from(BASE)) as u32;
            carry = sum / u64::from(BASE);
        }
        out.limbs[n] = carry as u32;
        out.normalize();
        Ok(out)
    }
    fn sub_abs_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Self, A> {
        let mut out = self.copy_on(a)?;
        out.negative = false;
        out.sub_abs_in_place_on(a, other)?;
        Ok(out)
    }
    fn sub_abs_in_place_on<A: ParseAdmission>(
        &mut self,
        a: &A,
        other: &Self,
    ) -> ParseResult<(), A> {
        let mut borrow = 0i64;
        for i in 0..self.limbs.len() {
            check_on(a)?;
            let value =
                i64::from(self.limbs[i]) - i64::from(*other.limbs.get(i).unwrap_or(&0)) - borrow;
            if value < 0 {
                self.limbs[i] = (value + i64::from(BASE)) as u32;
                borrow = 1;
            } else {
                self.limbs[i] = value as u32;
                borrow = 0;
            }
        }
        self.normalize();
        Ok(())
    }
    fn add_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Self, A> {
        if self.negative == other.negative {
            let mut out = self.add_abs_on(a, other)?;
            out.negative = self.negative && !out.is_zero();
            Ok(out)
        } else {
            let (large, small) = if self.cmp_abs(other) != Ordering::Less {
                (self, other)
            } else {
                (other, self)
            };
            let mut out = large.sub_abs_on(a, small)?;
            out.negative = large.negative && !out.is_zero();
            Ok(out)
        }
    }
    fn sub_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Self, A> {
        let mut opposite = other.copy_on(a)?;
        opposite.negative = !opposite.negative && !opposite.is_zero();
        self.add_on(a, &opposite)
    }
    fn mul_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Self, A> {
        check_on(a)?;
        if self.is_zero() || other.is_zero() {
            return Ok(Self::zero());
        }
        let n = self
            .limbs
            .len()
            .checked_add(other.limbs.len())
            .ok_or(ParseFailure::LayoutOverflow)?;
        let mut out = Self {
            negative: self.negative != other.negative,
            limbs: Self::buffer_on(a, n)?,
        };
        for (i, x) in self.limbs.iter().enumerate() {
            let mut carry = 0u64;
            for (j, y) in other.limbs.iter().enumerate() {
                check_on(a)?;
                let value = u64::from(out.limbs[i + j]) + u64::from(*x) * u64::from(*y) + carry;
                out.limbs[i + j] = (value % u64::from(BASE)) as u32;
                carry = value / u64::from(BASE);
            }
            out.limbs[i + other.limbs.len()] = carry as u32;
        }
        out.normalize();
        Ok(out)
    }
    fn pow10_on<A: ParseAdmission>(&self, a: &A, power: u32) -> ParseResult<Self, A> {
        check_on(a)?;
        if self.is_zero() {
            return Ok(Self::zero());
        }
        let shift = usize::try_from(power / 9).map_err(|_| ParseFailure::LayoutOverflow)?;
        let n = self
            .limbs
            .len()
            .checked_add(shift)
            .and_then(|v| v.checked_add(1))
            .ok_or(ParseFailure::LayoutOverflow)?;
        let mut out = Self {
            negative: self.negative,
            limbs: Self::buffer_on(a, n)?,
        };
        let factor = 10u64.pow(power % 9);
        let mut carry = 0u64;
        for (i, x) in self.limbs.iter().enumerate() {
            check_on(a)?;
            let value = u64::from(*x) * factor + carry;
            out.limbs[i + shift] = (value % u64::from(BASE)) as u32;
            carry = value / u64::from(BASE);
        }
        out.limbs[self.limbs.len() + shift] = carry as u32;
        out.normalize();
        Ok(out)
    }
    fn mul_small_into_on<A: ParseAdmission>(
        &self,
        a: &A,
        value: u32,
        out: &mut Self,
    ) -> ParseResult<(), A> {
        // Caller allocated the complete denominator+carry workspace once.
        out.limbs.resize(self.limbs.len() + 1, 0);
        let mut carry = 0u64;
        for (i, x) in self.limbs.iter().enumerate() {
            check_on(a)?;
            let v = u64::from(*x) * u64::from(value) + carry;
            out.limbs[i] = (v % u64::from(BASE)) as u32;
            carry = v / u64::from(BASE);
        }
        out.limbs[self.limbs.len()] = carry as u32;
        out.negative = false;
        out.normalize();
        Ok(())
    }
    fn div_rem_on<A: ParseAdmission>(
        &self,
        a: &A,
        denominator: &Self,
    ) -> ParseResult<(Self, Self), A> {
        let mut quotient = Self {
            negative: false,
            limbs: Self::buffer_on(a, self.limbs.len())?,
        };
        let work = denominator
            .limbs
            .len()
            .checked_add(1)
            .ok_or(ParseFailure::LayoutOverflow)?;
        let mut remainder = Self {
            negative: false,
            limbs: Self::buffer_on(a, work)?,
        };
        remainder.limbs.clear();
        let mut product = Self {
            negative: false,
            limbs: Self::buffer_on(a, work)?,
        };
        for i in (0..self.limbs.len()).rev() {
            check_on(a)?;
            remainder.limbs.insert(0, self.limbs[i]);
            remainder.normalize();
            let (mut low, mut high) = (0u32, BASE);
            while high - low > 1 {
                check_on(a)?;
                let mid = low + (high - low) / 2;
                denominator.mul_small_into_on(a, mid, &mut product)?;
                if product.cmp_abs(&remainder) != Ordering::Greater {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            quotient.limbs[i] = low;
            denominator.mul_small_into_on(a, low, &mut product)?;
            remainder.sub_abs_in_place_on(a, &product)?;
        }
        quotient.normalize();
        Ok((quotient, remainder))
    }
    fn increment_abs_on<A: ParseAdmission>(&mut self, a: &A) -> ParseResult<(), A> {
        let mut i = 0;
        loop {
            check_on(a)?;
            if i == self.limbs.len() {
                reserve_vec_on(a, &mut self.limbs, 1)?;
                self.limbs.push(1);
                break;
            }
            if self.limbs[i] + 1 < BASE {
                self.limbs[i] += 1;
                break;
            }
            self.limbs[i] = 0;
            i += 1;
        }
        Ok(())
    }
    fn div10_in_place_on<A: ParseAdmission>(&mut self, a: &A) -> ParseResult<(), A> {
        let mut carry = 0u64;
        for digit in self.limbs.iter_mut().rev() {
            check_on(a)?;
            let v = carry * u64::from(BASE) + u64::from(*digit);
            *digit = (v / 10) as u32;
            carry = v % 10;
        }
        self.normalize();
        Ok(())
    }
    pub fn lexical_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        struct DisplayInt<'i>(&'i Integer);
        impl std::fmt::Display for DisplayInt<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                if self.0.is_zero() {
                    return f.write_str("0");
                }
                if self.0.negative {
                    f.write_str("-")?;
                }
                for (index, digit) in self.0.limbs.iter().rev().enumerate() {
                    // CountFmt already polls the original admission for every write.
                    if index == 0 {
                        write!(f, "{digit}")?;
                    } else {
                        write!(f, "{digit:09}")?;
                    }
                }
                Ok(())
            }
        }
        format_on(a, format_args!("{}", DisplayInt(self)))
    }
}

#[derive(Debug)]
pub struct Decimal {
    coefficient: Integer,
    scale: u32,
}
impl Decimal {
    fn parse_on<A: ParseAdmission>(a: &A, raw: &str) -> ParseResult<Self, A> {
        let (int, frac) = raw.split_once('.').unwrap_or((raw, ""));
        let joined = format_on(a, format_args!("{int}{frac}"))?;
        Ok(Self {
            coefficient: Integer::parse_on(a, &joined)?,
            scale: u32::try_from(frac.len()).map_err(|_| ParseFailure::LayoutOverflow)?,
        })
    }
    fn align_on<A: ParseAdmission>(
        &self,
        a: &A,
        other: &Self,
    ) -> ParseResult<(Integer, Integer, u32), A> {
        let scale = self.scale.max(other.scale);
        Ok((
            self.coefficient.pow10_on(a, scale - self.scale)?,
            other.coefficient.pow10_on(a, scale - other.scale)?,
            scale,
        ))
    }
    fn cmp_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Ordering, A> {
        let (x, y, _) = self.align_on(a, other)?;
        Ok(x.cmp_signed(&y))
    }
    fn div_on<A: ParseAdmission>(&self, a: &A, other: &Self) -> ParseResult<Option<Self>, A> {
        check_on(a)?;
        if other.coefficient.is_zero() {
            return Ok(None);
        }
        let mut numerator = self.coefficient.pow10_on(a, other.scale)?;
        let mut denominator = other.coefficient.pow10_on(a, self.scale)?;
        let negative = numerator.negative != denominator.negative && !numerator.is_zero();
        numerator.negative = false;
        denominator.negative = false;
        // Original algorithm: exact if divisible at any scale0..34; otherwise
        // absolute quotient/remainder at34 digits, ties rounded half-even.
        for scale in 0..=DIV_SCALE {
            let expanded = numerator.pow10_on(a, scale)?;
            let (mut q, r) = expanded.div_rem_on(a, &denominator)?;
            if r.is_zero() {
                q.negative = negative && !q.is_zero();
                return Ok(Some(Self {
                    coefficient: q,
                    scale,
                }));
            }
            if scale == DIV_SCALE {
                let twice = r.add_abs_on(a, &r)?;
                let round = twice.cmp_abs(&denominator);
                if round == Ordering::Greater
                    || round == Ordering::Equal && q.limbs.first().is_some_and(|v| v % 2 != 0)
                {
                    q.increment_abs_on(a)?;
                }
                q.negative = negative && !q.is_zero();
                return Ok(Some(Self {
                    coefficient: q,
                    scale,
                }));
            }
        }
        unreachable!()
    }
    fn lexical_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        let mut coefficient = self.coefficient.copy_on(a)?;
        let mut scale = self.scale;
        while scale > 0
            && (coefficient.is_zero() || coefficient.limbs.first().is_some_and(|v| v % 10 == 0))
        {
            coefficient.div10_in_place_on(a)?;
            scale -= 1;
        }
        let digits = coefficient.lexical_on(a)?;
        let (sign, body) = digits
            .strip_prefix('-')
            .map_or(("", digits.as_str()), |v| ("-", v));
        if scale == 0 {
            return format_on(a, format_args!("{sign}{body}.0"));
        }
        let places = usize::try_from(scale).map_err(|_| ParseFailure::LayoutOverflow)?;
        if places >= body.len() {
            // Formatting width writes actual zero bytes through CountFmt then
            // the admitted String. No temporary repeat()/opaque allocation.
            format_on(
                a,
                format_args!("{sign}0.{:0>width$}{body}", "", width = places - body.len()),
            )
        } else {
            let split = body.len() - places;
            format_on(
                a,
                format_args!("{sign}{}.{}", &body[..split], &body[split..]),
            )
        }
    }
}

#[derive(Debug)]
pub enum Number {
    Int(i128),
    Big(Integer),
    Decimal(Decimal),
    Double(f64),
}
#[derive(Debug)]
pub enum NumericProbe {
    Numeric(Number),
    IllTyped,
    NotNumeric,
}
#[derive(Clone, Copy)]
pub enum Arithmetic {
    Add,
    Sub,
    Mul,
    Div,
}
pub fn integer_lexical(raw: &str) -> bool {
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}
pub fn decimal_lexical(raw: &str) -> bool {
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    if digits.is_empty() {
        return false;
    }
    match digits.split_once('.') {
        Some((a, b)) => {
            !(a.is_empty() && b.is_empty())
                && a.bytes().chain(b.bytes()).all(|v| v.is_ascii_digit())
        }
        None => digits.bytes().all(|v| v.is_ascii_digit()),
    }
}
pub fn probe_on<A: ParseAdmission>(a: &A, term: &Term) -> ParseResult<NumericProbe, A> {
    check_on(a)?;
    let Term::Literal(l) = term else {
        return Ok(NumericProbe::NotNumeric);
    };
    let raw = l.lexical.trim();
    let result = match l.datatype.as_ref().map(|v| v.0.as_str()) {
        Some(XSD_INTEGER) if integer_lexical(raw) => {
            NumericProbe::Numeric(match raw.parse::<i128>() {
                Ok(v) => Number::Int(v),
                Err(_) => Number::Big(Integer::parse_on(a, raw)?),
            })
        }
        Some(XSD_INTEGER) => NumericProbe::IllTyped,
        Some(XSD_DECIMAL) if decimal_lexical(raw) => {
            NumericProbe::Numeric(Number::Decimal(Decimal::parse_on(a, raw)?))
        }
        Some(XSD_DECIMAL) => NumericProbe::IllTyped,
        Some(XSD_DOUBLE) | Some(XSD_FLOAT) => match raw.parse::<f64>() {
            Ok(v) => NumericProbe::Numeric(Number::Double(v)),
            Err(_) => NumericProbe::IllTyped,
        },
        _ => NumericProbe::NotNumeric,
    };
    check_on(a)?;
    Ok(result)
}
fn exact_on<A: ParseAdmission>(a: &A, n: &Number) -> ParseResult<Decimal, A> {
    Ok(match n {
        Number::Int(v) => Decimal {
            coefficient: Integer::parse_on(a, &format_on(a, format_args!("{v}"))?)?,
            scale: 0,
        },
        Number::Big(v) => Decimal {
            coefficient: v.copy_on(a)?,
            scale: 0,
        },
        Number::Decimal(v) => Decimal {
            coefficient: v.coefficient.copy_on(a)?,
            scale: v.scale,
        },
        Number::Double(_) => unreachable!(),
    })
}
fn double_on<A: ParseAdmission>(a: &A, n: &Number) -> ParseResult<f64, A> {
    check_on(a)?;
    Ok(match n {
        Number::Int(v) => *v as f64,
        Number::Big(v) => v.lexical_on(a)?.parse().unwrap_or(f64::NAN),
        Number::Decimal(v) => {
            v.coefficient
                .lexical_on(a)?
                .parse::<f64>()
                .unwrap_or(f64::NAN)
                / 10f64.powi(v.scale as i32)
        }
        Number::Double(v) => *v,
    })
}
pub fn compare_on<A: ParseAdmission>(
    a: &A,
    x: &Number,
    y: &Number,
) -> ParseResult<Option<Ordering>, A> {
    check_on(a)?;
    if matches!(x, Number::Double(_)) || matches!(y, Number::Double(_)) {
        return Ok(double_on(a, x)?.partial_cmp(&double_on(a, y)?));
    }
    let result = exact_on(a, x)?.cmp_on(a, &exact_on(a, y)?)?;
    check_on(a)?;
    Ok(Some(result))
}
pub fn nonzero_on<A: ParseAdmission>(a: &A, n: &Number) -> ParseResult<bool, A> {
    check_on(a)?;
    Ok(match n {
        Number::Int(v) => *v != 0,
        Number::Big(v) => !v.is_zero(),
        Number::Decimal(v) => !v.coefficient.is_zero(),
        Number::Double(v) => *v != 0.0 && !v.is_nan(),
    })
}
fn literal_on<A: ParseAdmission>(a: &A, lexical: String, dt: &str) -> ParseResult<Term, A> {
    Ok(Term::Literal(Literal {
        lexical,
        datatype: Some(NamedNode(text_on(a, dt)?)),
        lang: None,
        dir: None,
    }))
}
fn double_term_on<A: ParseAdmission>(a: &A, value: f64) -> ParseResult<Term, A> {
    let raw = format_on(a, format_args!("{value:e}"))?;
    let (mant, exp) = raw.split_once('e').unwrap_or((raw.as_str(), "0"));
    let lexical = if mant.contains('.') {
        format_on(a, format_args!("{mant}E{exp}"))?
    } else {
        format_on(a, format_args!("{mant}.0E{exp}"))?
    };
    literal_on(a, lexical, XSD_DOUBLE)
}
pub fn arithmetic_on<A: ParseAdmission>(
    a: &A,
    left: &Term,
    right: &Term,
    op: Arithmetic,
) -> NumericResult<Term, A> {
    let (NumericProbe::Numeric(x), NumericProbe::Numeric(y)) =
        (probe_on(a, left)?, probe_on(a, right)?)
    else {
        return Err(NumericFailure::Value(
            "arithmetic requires numeric operands",
        ));
    };
    if matches!(x, Number::Double(_)) || matches!(y, Number::Double(_)) {
        let (x, y) = (double_on(a, &x)?, double_on(a, &y)?);
        let value = match op {
            Arithmetic::Add => x + y,
            Arithmetic::Sub => x - y,
            Arithmetic::Mul => x * y,
            Arithmetic::Div => {
                if y == 0.0 {
                    return Err(NumericFailure::Value("division by zero"));
                }
                x / y
            }
        };
        return Ok(double_term_on(a, value)?);
    }
    if let (Number::Int(x), Number::Int(y)) = (&x, &y) {
        let value = match op {
            Arithmetic::Add => x.checked_add(*y),
            Arithmetic::Sub => x.checked_sub(*y),
            Arithmetic::Mul => x.checked_mul(*y),
            Arithmetic::Div => None,
        };
        if let Some(value) = value {
            return Ok(literal_on(
                a,
                format_on(a, format_args!("{value}"))?,
                XSD_INTEGER,
            )?);
        }
    }
    let integer = !matches!(op, Arithmetic::Div)
        && !matches!(x, Number::Decimal(_))
        && !matches!(y, Number::Decimal(_));
    let (x, y) = (exact_on(a, &x)?, exact_on(a, &y)?);
    let value = match op {
        Arithmetic::Add | Arithmetic::Sub => {
            let (xx, yy, scale) = x.align_on(a, &y)?;
            Decimal {
                coefficient: if matches!(op, Arithmetic::Add) {
                    xx.add_on(a, &yy)?
                } else {
                    xx.sub_on(a, &yy)?
                },
                scale,
            }
        }
        Arithmetic::Mul => Decimal {
            coefficient: x.coefficient.mul_on(a, &y.coefficient)?,
            scale: x
                .scale
                .checked_add(y.scale)
                .ok_or(ParseFailure::LayoutOverflow)?,
        },
        Arithmetic::Div => x
            .div_on(a, &y)?
            .ok_or(NumericFailure::Value("division by zero"))?,
    };
    let lexical = if integer {
        value.coefficient.lexical_on(a)?
    } else {
        value.lexical_on(a)?
    };
    Ok(literal_on(
        a,
        lexical,
        if integer { XSD_INTEGER } else { XSD_DECIMAL },
    )?)
}
