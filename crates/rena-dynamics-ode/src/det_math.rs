//! Pure-Rust, platform-independent IEEE-754 deterministic `exp`, `ln`, and `pow` (`WP-P2-1`).
//!
//! Uses only basic IEEE-754 binary64 `+`, `-`, `*`, `/` arithmetic (no OS `libm`, no `mul_add` FMA,
//! and no external crates) with double-double intermediate precision so Windows and Linux yield
//! bit-identical results across all representable domains.

const DD_LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fefa_39ef);
const DD_LN2_LO: f64 = f64::from_bits(0x3c7a_bc9e_3b39_803f);
const INV_LN2: f64 = core::f64::consts::LOG2_E;
const SQRT_2: f64 = f64::from_bits(0x3ff6_a09e_667f_3bcd);
const EXP_OVERFLOW_BOUND: f64 = 709.782_712_893_384;
const EXP_UNDERFLOW_BOUND: f64 = -745.133_219_101_941_2;

#[inline]
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let v = s - a;
    let e = (a - (s - v)) + (b - v);
    (s, e)
}

#[inline]
fn split(a: f64) -> (f64, f64) {
    const VELTKAMP: f64 = 134_217_729.0; // 2^27 + 1
    let t = VELTKAMP * a;
    let hi = t - (t - a);
    let lo = a - hi;
    (hi, lo)
}

#[inline]
fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    let (ah, al) = split(a);
    let (bh, bl) = split(b);
    let err = ((ah * bh - p) + ah * bl + al * bh) + al * bl;
    (p, err)
}

#[inline]
fn dd_renorm(hi: f64, lo: f64) -> (f64, f64) {
    two_sum(hi, lo)
}

#[inline]
fn dd_add(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (sh, sl) = two_sum(a.0, b.0);
    let (th, tl) = two_sum(a.1, b.1);
    let (vh, vl) = two_sum(sh, sl + th);
    two_sum(vh, vl + tl)
}

#[inline]
fn dd_add_f64(a: (f64, f64), b: f64) -> (f64, f64) {
    let (sh, sl) = two_sum(a.0, b);
    two_sum(sh, sl + a.1)
}

#[inline]
fn dd_sub(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    dd_add(a, (-b.0, -b.1))
}

#[inline]
fn dd_mul(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (ph, pl) = two_prod(a.0, b.0);
    let err = a.0 * b.1 + a.1 * b.0;
    two_sum(ph, pl + err)
}

#[inline]
fn dd_mul_f64(a: (f64, f64), b: f64) -> (f64, f64) {
    let (ph, pl) = two_prod(a.0, b);
    two_sum(ph, pl + a.1 * b)
}

#[inline]
fn dd_div(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let q1 = a.0 / b.0;
    let r = dd_sub(a, dd_mul_f64(b, q1));
    let q2 = r.0 / b.0;
    let r2 = dd_sub(r, dd_mul_f64(b, q2));
    let q3 = r2.0 / b.0;
    let (s, e) = two_sum(q1, q2);
    dd_renorm(s, e + q3)
}

#[inline]
fn dd_div_f64(a: (f64, f64), b: f64) -> (f64, f64) {
    dd_div(a, (b, 0.0))
}

#[inline]
fn pow2_factor(exp: i32) -> f64 {
    debug_assert!((-1022..=1023).contains(&exp));
    f64::from_bits(((exp + 1023) as u64) << 52)
}

#[inline]
fn scale_pow2(y: f64, k: i32) -> f64 {
    if k == 0 {
        return y;
    }
    if (-1022..=1023).contains(&k) {
        return y * pow2_factor(k);
    }
    if k > 1023 {
        if k > 2046 {
            return f64::INFINITY;
        }
        return (y * pow2_factor(512)) * pow2_factor(k - 512);
    }
    if k < -1075 {
        return 0.0;
    }
    // Single gradual-underflow rounding step into subnormal range.
    (y * pow2_factor(k + 53)) * pow2_factor(-53)
}

fn det_exp_dd(raw_hi: f64, raw_lo: f64) -> f64 {
    if raw_hi.is_nan() || raw_lo.is_nan() {
        return f64::NAN;
    }
    let (x_hi, x_lo) = two_sum(raw_hi, raw_lo);
    if x_hi > EXP_OVERFLOW_BOUND {
        return f64::INFINITY;
    }
    if x_hi < EXP_UNDERFLOW_BOUND {
        return 0.0;
    }
    if x_hi == 0.0 && x_lo == 0.0 {
        return 1.0;
    }

    let k = if x_hi >= 0.0 {
        (x_hi * INV_LN2 + 0.5) as i32
    } else {
        (x_hi * INV_LN2 - 0.5) as i32
    };
    let kf = k as f64;
    let k_ln2 = dd_add_f64(two_prod(kf, DD_LN2_HI), kf * DD_LN2_LO);
    let r = dd_sub((x_hi, x_lo), k_ln2);

    // 20-term Horner polynomial for exp(r) on |r| <= ln(2)/2 gives ~95 bits.
    let mut acc = (1.0, 0.0);
    for n in (1..=20).rev() {
        acc = dd_add_f64(dd_div_f64(dd_mul(acc, r), n as f64), 1.0);
    }
    let y = acc.0 + acc.1;
    scale_pow2(y, k)
}

fn det_ln_dd(mut x: f64) -> (f64, f64) {
    let mut k: i32 = 0;
    let bits = x.to_bits();
    if (bits >> 52) == 0 {
        // Normalize subnormals into normal binary64 range before extracting exponent.
        x *= pow2_factor(54);
        k -= 54;
    }
    let norm_bits = x.to_bits();
    let exp_bits = ((norm_bits >> 52) & 0x7ff) as i32;
    k += exp_bits - 1023;
    let mut m = f64::from_bits((norm_bits & 0x000f_ffff_ffff_ffff) | (1023u64 << 52));
    if m > SQRT_2 {
        m *= 0.5;
        k += 1;
    }

    // Now m in [sqrt(0.5), sqrt(2)], so |s| <= 0.17158 and s^2 <= 0.02944.
    let s = dd_div((m - 1.0, 0.0), two_sum(m, 1.0));
    let s2 = dd_mul(s, s);
    let mut acc = (0.0, 0.0);
    for j in (0..=18).rev() {
        let term = dd_div_f64((1.0, 0.0), (2 * j + 1) as f64);
        acc = dd_add(dd_mul(acc, s2), term);
    }
    let ln_m = dd_mul(dd_mul_f64(s, 2.0), acc);
    let kf = k as f64;
    let k_ln2 = dd_add_f64(two_prod(kf, DD_LN2_HI), kf * DD_LN2_LO);
    dd_add(ln_m, k_ln2)
}

#[inline]
fn is_odd_integer(v: f64) -> bool {
    v.is_finite() && v.fract() == 0.0 && (v.abs() % 2.0) == 1.0
}

#[inline]
fn exact_pow_u32(mut base: f64, mut exp: u32) -> f64 {
    let mut acc = 1.0;
    while exp > 0 {
        if (exp & 1) == 1 {
            acc *= base;
        }
        exp >>= 1;
        if exp > 0 {
            base *= base;
        }
    }
    acc
}

/// Deterministic binary64 exponential `e^x`.
pub fn det_exp(x: f64) -> f64 {
    det_exp_dd(x, 0.0)
}

/// Deterministic binary64 natural logarithm `ln(x)`.
pub fn det_ln(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return f64::INFINITY;
    }
    if x == 1.0 {
        return 0.0;
    }
    let (hi, lo) = det_ln_dd(x);
    hi + lo
}

/// Deterministic binary64 power `base^exp`.
pub fn det_pow(base: f64, exp: f64) -> f64 {
    if exp == 0.0 {
        return 1.0;
    }
    if base.is_nan() || exp.is_nan() {
        return f64::NAN;
    }
    if base == 1.0 {
        return 1.0;
    }
    if exp == 1.0 {
        return base;
    }
    if base == 0.0 {
        let neg_odd = base.is_sign_negative() && is_odd_integer(exp);
        if exp > 0.0 {
            return if neg_odd { -0.0 } else { 0.0 };
        }
        return if neg_odd {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if base.is_infinite() {
        let neg_odd = base.is_sign_negative() && is_odd_integer(exp);
        if exp > 0.0 {
            return if neg_odd {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        return if neg_odd { -0.0 } else { 0.0 };
    }
    if exp.is_infinite() {
        let ab = base.abs();
        if ab == 1.0 {
            return 1.0;
        }
        return if (ab > 1.0) == exp.is_sign_positive() {
            f64::INFINITY
        } else {
            0.0
        };
    }

    let mut sign = 1.0;
    let abs_base = if base < 0.0 {
        if exp.fract() != 0.0 {
            return f64::NAN;
        }
        if is_odd_integer(exp) {
            sign = -1.0;
        }
        -base
    } else {
        base
    };

    if exp.fract() == 0.0 && (0.0..=64.0).contains(&exp) {
        return sign * exact_pow_u32(abs_base, exp as u32);
    }

    let ln_dd = det_ln_dd(abs_base);
    let est = exp * ln_dd.0;
    if est > 750.0 {
        return sign * f64::INFINITY;
    }
    if est < -750.0 {
        return sign * 0.0;
    }
    let prod = dd_mul_f64(ln_dd, exp);
    sign * det_exp_dd(prod.0, prod.1)
}
