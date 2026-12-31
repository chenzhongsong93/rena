use crate::error::{SpiError, SpiResult};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const MAX_DIM_EXPR_LEN: usize = 512;
pub const MAX_DIM_EXPR_DEPTH: usize = 32;

/// Open dimensional algebra vector mapping base unit names to integer exponents.
/// Zero exponents are normalized out so `grain_dan / grain_dan == dimensionless`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct DimensionVector {
    exponents: BTreeMap<String, i16>,
}

impl DimensionVector {
    pub fn dimensionless() -> Self {
        Self {
            exponents: BTreeMap::new(),
        }
    }

    pub fn base(name: impl Into<String>) -> SpiResult<Self> {
        let name = name.into();
        if !is_valid_base_ident(&name) {
            return Err(SpiError::InvalidDimension(format!(
                "invalid base dimension name: '{name}'"
            )));
        }
        let mut exponents = BTreeMap::new();
        exponents.insert(name, 1);
        Ok(Self { exponents })
    }

    pub fn is_dimensionless(&self) -> bool {
        self.exponents.is_empty()
    }

    pub fn exponents(&self) -> &BTreeMap<String, i16> {
        &self.exponents
    }

    pub fn mul(&self, other: &Self) -> SpiResult<Self> {
        let mut out = self.exponents.clone();
        for (k, v) in &other.exponents {
            let next = out
                .get(k)
                .copied()
                .unwrap_or(0)
                .checked_add(*v)
                .ok_or_else(|| {
                    SpiError::InvalidDimension(format!("dimension exponent overflow on '{k}'"))
                })?;
            if next == 0 {
                out.remove(k);
            } else {
                out.insert(k.clone(), next);
            }
        }
        Ok(Self { exponents: out })
    }

    pub fn div(&self, other: &Self) -> SpiResult<Self> {
        let inv = other.pow(-1)?;
        self.mul(&inv)
    }

    pub fn pow(&self, exp: i16) -> SpiResult<Self> {
        if exp == 0 {
            return Ok(Self::dimensionless());
        }
        let mut out = BTreeMap::new();
        for (k, v) in &self.exponents {
            let next = v.checked_mul(exp).ok_or_else(|| {
                SpiError::InvalidDimension(format!("dimension exponent overflow on '{k}'"))
            })?;
            if next != 0 {
                out.insert(k.clone(), next);
            }
        }
        Ok(Self { exponents: out })
    }

    pub fn sqrt(&self) -> SpiResult<Self> {
        if self.exponents.is_empty() {
            return Ok(Self::dimensionless());
        }
        let mut out = BTreeMap::new();
        for (k, v) in &self.exponents {
            if v % 2 != 0 {
                return Err(SpiError::InvalidDimension(format!(
                    "sqrt requires even exponent on dimension '{k}', got {v}"
                )));
            }
            out.insert(k.clone(), v / 2);
        }
        Ok(Self { exponents: out })
    }

    /// Parses expressions such as `1`, `dimensionless`, `grain_dan/day`, `grain_dan/(soldier*day)`.
    pub fn parse(spec: &str) -> SpiResult<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(SpiError::InvalidDimension(
                "empty dimension specification".into(),
            ));
        }
        if trimmed.len() > MAX_DIM_EXPR_LEN {
            return Err(SpiError::InvalidDimension(format!(
                "dimension expression length {} exceeds MAX_DIM_EXPR_LEN ({MAX_DIM_EXPR_LEN})",
                trimmed.len()
            )));
        }
        let mut parser = DimParser::new(trimmed);
        let dim = parser.parse_expr()?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(SpiError::InvalidDimension(format!(
                "unexpected trailing token in dimension '{trimmed}'"
            )));
        }
        Ok(dim)
    }
}

impl fmt::Display for DimensionVector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.exponents.is_empty() {
            return f.write_str("1");
        }
        let mut num = Vec::new();
        let mut den = Vec::new();
        for (k, v) in &self.exponents {
            if *v > 0 {
                if *v == 1 {
                    num.push(k.clone());
                } else {
                    num.push(format!("{k}^{v}"));
                }
            } else if *v < 0 {
                let abs = -v;
                if abs == 1 {
                    den.push(k.clone());
                } else {
                    den.push(format!("{k}^{abs}"));
                }
            }
        }
        let num_str = if num.is_empty() {
            "1".to_string()
        } else {
            num.join("*")
        };
        if den.is_empty() {
            f.write_str(&num_str)
        } else if den.len() == 1 {
            write!(f, "{num_str}/{}", den[0])
        } else {
            write!(f, "{num_str}/({})", den.join("*"))
        }
    }
}

fn is_valid_base_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if s == "dimensionless" {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct DimParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> DimParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn skip_ws(&mut self) {
        while !self.is_eof() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> SpiResult<DimensionVector> {
        let mut acc = self.parse_term()?;
        while let Some(op) = self.peek() {
            if op == b'*' {
                self.pos += 1;
                let rhs = self.parse_term()?;
                acc = acc.mul(&rhs)?;
            } else if op == b'/' {
                self.pos += 1;
                let rhs = self.parse_term()?;
                acc = acc.div(&rhs)?;
            } else {
                break;
            }
        }
        Ok(acc)
    }

    fn parse_term(&mut self) -> SpiResult<DimensionVector> {
        let factor = self.parse_factor()?;
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exp = self.parse_signed_i16()?;
            factor.pow(exp)
        } else {
            Ok(factor)
        }
    }

    fn parse_factor(&mut self) -> SpiResult<DimensionVector> {
        let Some(ch) = self.peek() else {
            return Err(SpiError::InvalidDimension(
                "unexpected end of dimension".into(),
            ));
        };
        if ch == b'(' {
            if self.depth >= MAX_DIM_EXPR_DEPTH {
                return Err(SpiError::InvalidDimension(format!(
                    "dimension nesting depth exceeds MAX_DIM_EXPR_DEPTH ({MAX_DIM_EXPR_DEPTH})"
                )));
            }
            self.pos += 1;
            self.depth += 1;
            let inner_res = self.parse_expr();
            self.depth -= 1;
            let inner = inner_res?;
            if self.peek() != Some(b')') {
                return Err(SpiError::InvalidDimension("missing closing ')'".into()));
            }
            self.pos += 1;
            return Ok(inner);
        }
        if ch == b'1' {
            self.pos += 1;
            return Ok(DimensionVector::dimensionless());
        }
        let start = self.pos;
        while !self.is_eof() {
            let b = self.bytes[self.pos];
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let ident = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| SpiError::InvalidDimension("non-utf8 dimension token".into()))?;
        if ident == "dimensionless" {
            return Ok(DimensionVector::dimensionless());
        }
        DimensionVector::base(ident)
    }

    fn parse_signed_i16(&mut self) -> SpiResult<i16> {
        self.skip_ws();
        let start = self.pos;
        if !self.is_eof() && (self.bytes[self.pos] == b'-' || self.bytes[self.pos] == b'+') {
            self.pos += 1;
        }
        while !self.is_eof() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| SpiError::InvalidDimension("invalid exponent".into()))?;
        slice.parse::<i16>().map_err(|_| {
            SpiError::InvalidDimension(format!("invalid dimension exponent '{slice}'"))
        })
    }
}

/// Finite real value paired with an open `DimensionVector`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Quantity {
    pub value: f64,
    pub unit: DimensionVector,
}

impl Quantity {
    pub fn new(value: f64, unit: DimensionVector) -> SpiResult<Self> {
        if !value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "quantity value must be finite, got {value}"
            )));
        }
        Ok(Self { value, unit })
    }

    pub fn scalar(value: f64) -> SpiResult<Self> {
        Self::new(value, DimensionVector::dimensionless())
    }

    pub fn checked_add(&self, other: &Self, context: &str) -> SpiResult<Self> {
        if self.unit != other.unit {
            return Err(SpiError::UnitMismatch {
                expected: self.unit.to_string(),
                actual: other.unit.to_string(),
                context: context.to_string(),
            });
        }
        Self::new(self.value + other.value, self.unit.clone())
    }

    pub fn checked_sub(&self, other: &Self, context: &str) -> SpiResult<Self> {
        if self.unit != other.unit {
            return Err(SpiError::UnitMismatch {
                expected: self.unit.to_string(),
                actual: other.unit.to_string(),
                context: context.to_string(),
            });
        }
        Self::new(self.value - other.value, self.unit.clone())
    }

    pub fn checked_mul(&self, other: &Self) -> SpiResult<Self> {
        let unit = self.unit.mul(&other.unit)?;
        Self::new(self.value * other.value, unit)
    }

    pub fn checked_div(&self, other: &Self) -> SpiResult<Self> {
        if other.value == 0.0 {
            return Err(SpiError::NonFiniteNumber("division by zero".into()));
        }
        let unit = self.unit.div(&other.unit)?;
        Self::new(self.value / other.value, unit)
    }
}

/// Explicit scalar unit conversion factor (`to = from * factor`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitConversion {
    pub from: String,
    pub to: String,
    pub factor: f64,
}

/// Registry of declared base dimensions and linear unit conversions.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DimensionRegistry {
    allowed_bases: BTreeSet<String>,
    conversions: BTreeMap<(String, String), f64>,
}

impl DimensionRegistry {
    pub fn from_bases<I, S>(bases: I, conversions: Vec<UnitConversion>) -> SpiResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut reg = Self::default();
        for b in bases {
            reg.register_base(b)?;
        }
        for conv in conversions {
            reg.register_conversion(conv)?;
        }
        Ok(reg)
    }

    pub fn register_base(&mut self, name: impl Into<String>) -> SpiResult<()> {
        let name = name.into();
        if !is_valid_base_ident(&name) {
            return Err(SpiError::InvalidDimension(format!(
                "invalid base dimension: '{name}'"
            )));
        }
        self.allowed_bases.insert(name);
        Ok(())
    }

    pub fn register_conversion(&mut self, conv: UnitConversion) -> SpiResult<()> {
        if !conv.factor.is_finite() || conv.factor <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "conversion factor must be finite positive: {}",
                conv.factor
            )));
        }
        self.conversions
            .insert((conv.from.clone(), conv.to.clone()), conv.factor);
        self.conversions
            .insert((conv.to, conv.from), 1.0 / conv.factor);
        Ok(())
    }

    pub fn validate_dimension(&self, dim: &DimensionVector) -> SpiResult<()> {
        if self.allowed_bases.is_empty() {
            return Ok(());
        }
        for base in dim.exponents.keys() {
            if !self.allowed_bases.contains(base) {
                return Err(SpiError::InvalidDimension(format!(
                    "undeclared base dimension '{base}'"
                )));
            }
        }
        Ok(())
    }

    pub fn conversion_factor(&self, from: &str, to: &str) -> Option<f64> {
        if from == to {
            return Some(1.0);
        }
        self.conversions
            .get(&(from.to_string(), to.to_string()))
            .copied()
    }
}
