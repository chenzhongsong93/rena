//! `#151` 标量范围约束解析与 `§2.1.4` `0xA..=0xE` 全族端点投影引擎。
//!
//! 职责：
//! 1. 将 `FILTER` 顶层合取链（`&&`）中的 `<, <=, >, >=, =` 拆分为目标变量上的
//!    `ScalarRangeConstraint` 与不可下推 `residual`（严格拒收 `Exists`/`NotExists`/
//!    未知函数或静态错表达式）；
//! 2. 实现 `§2.1.4` 自包含全族端点矩阵（含 `0xA` 规范布尔、`0xB` `61` 轮整数二分、
//!    `0xC` 数学 `floor` + `±4 ULP` `Inner/Outer/Shell`、`0xD` 正负零缝隙与 `±2^64`
//!    及 `prev/next_valid_double_id` 空集、`0xE` 带时区 UTC 微秒），保证对所有对象
//!    `Inner ⊆ 真集 ⊆ Outer`，`Shell = Outer \ Inner` 均由原 `eval_filter` 逐条复核。

use crate::algebra::Expr;
use crate::exec::numtower::{is_integer_lexical, Decimal};
use crate::exec::physical::{
    expr_may_raise_static_error, XSD_BOOLEAN, XSD_DATETIME, XSD_DECIMAL, XSD_DOUBLE, XSD_INTEGER,
};
use num_bigint::BigInt;
use rena_rdf::datetime::DateTime;
use rena_rdf::inline_term::{
    encode_inline_datetime_us, encode_inline_decimal_scaled, encode_inline_f64, encode_inline_i64,
    inline_dec_as_f64_exact, next_valid_double_id, prev_valid_double_id, INLINE_BOOL_FALSE_ID,
    INLINE_BOOL_TRUE_ID, INLINE_DBL_MAX_ID, INLINE_DBL_MIN_ID, INLINE_DBL_NEG_SUB_ZERO_ID,
    INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_ZERO_ID, INLINE_DEC_MAX_ID, INLINE_DEC_MIN_ID,
    INLINE_DT_MAX_ID, INLINE_DT_MAX_US, INLINE_DT_MIN_ID, INLINE_DT_MIN_US, INLINE_INT_MAX_ID,
    INLINE_INT_MIN_ID, INLINE_SIGNED_MAX, INLINE_SIGNED_MIN,
};
use rena_rdf::term::Term;
use rena_storage::PredObjectTagMask;
use std::cmp::Ordering;

/// 可下推单变量比较操作符（首期严格限 `<, <=, >, >=, =`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeCmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

impl RangeCmpOp {
    /// 左右互换等价操作符：`c op ?x` 等价于 `?x flip(op) c`
    #[inline]
    pub fn flip(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
            Self::Eq => Self::Eq,
        }
    }
}

/// 标量比较常量（由字面量或规范 `"0"^^xsd:integer - c` 一元负号折叠而来）
#[derive(Debug, Clone, PartialEq)]
pub enum RangeBoundConst {
    Bool(bool),
    Int(BigInt),
    Dec(Decimal),
    Dbl(f64),
    Dt(i128),
}

/// 单个提取出的标量范围约束，保留原始 AST `Expr` 以供 `Shell` 回退交 `eval_filter` 精确校验
#[derive(Debug, Clone, PartialEq)]
pub struct ScalarRangeConstraint {
    pub op: RangeCmpOp,
    pub bound: RangeBoundConst,
    pub expr: Expr,
}

/// 单个内联族上的保守区间投影：满足 `inner ⊆ 真集 ⊆ outer`（`None` 表示空集 `∅`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FamilyInterval {
    pub outer: Option<(u64, u64)>,
    pub inner: Option<(u64, u64)>,
}

impl FamilyInterval {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            outer: None,
            inner: None,
        }
    }

    #[inline]
    pub(crate) fn exact(lo: u64, hi: u64) -> Self {
        if lo <= hi {
            Self {
                outer: Some((lo, hi)),
                inner: Some((lo, hi)),
            }
        } else {
            Self::empty()
        }
    }

    #[inline]
    pub(crate) fn shell(lo: u64, hi: u64) -> Self {
        if lo <= hi {
            Self {
                outer: Some((lo, hi)),
                inner: None,
            }
        } else {
            Self::empty()
        }
    }

    #[inline]
    pub(crate) fn new(outer: Option<(u64, u64)>, inner: Option<(u64, u64)>) -> Self {
        let valid_outer = outer.filter(|(lo, hi)| lo <= hi);
        let valid_inner = match (valid_outer, inner) {
            (Some((olo, ohi)), Some((ilo, ihi))) => {
                let lo = olo.max(ilo);
                let hi = ohi.min(ihi);
                (lo <= hi).then_some((lo, hi))
            }
            _ => None,
        };
        Self {
            outer: valid_outer,
            inner: valid_inner,
        }
    }

    #[inline]
    pub(crate) fn intersect(self, other: Self) -> Self {
        let outer = intersect_opt_range(self.outer, other.outer);
        let inner = if outer.is_some() {
            intersect_opt_range(self.inner, other.inner)
        } else {
            None
        };
        Self::new(outer, inner)
    }
}

#[inline]
fn intersect_opt_range(a: Option<(u64, u64)>, b: Option<(u64, u64)>) -> Option<(u64, u64)> {
    match (a, b) {
        (Some((alo, ahi)), Some((blo, bhi))) => {
            let lo = alo.max(blo);
            let hi = ahi.min(bhi);
            (lo <= hi).then_some((lo, hi))
        }
        _ => None,
    }
}

/// 跨族汇总并去重合并后的有序闭合扫描区间及 `Inner` 必中集合
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveRangeSegments {
    pub outer: Vec<(u64, u64)>,
    pub inner: Vec<(u64, u64)>,
}

impl ActiveRangeSegments {
    #[inline]
    pub(crate) fn is_in_inner(&self, id: u64) -> bool {
        self.inner.iter().any(|&(lo, hi)| id >= lo && id <= hi)
    }
}

fn merge_sorted_segments(mut segs: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    if segs.is_empty() {
        return segs;
    }
    segs.sort_unstable_by_key(|&(lo, hi)| (lo, hi));
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(segs.len());
    for (lo, hi) in segs {
        if lo > hi {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if lo <= last.1.saturating_add(1) {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    merged
}

/// 将顶层合取链（`&&`）拆分为针对 `target_var` 的可下推范围约束与 `residual` 剩余表达式。
/// 含 `Exists`/`NotExists`/未知函数等静态错表达时整体拒绝拆吸，完整保留原表达式进 `residual`。
pub(crate) fn extract_conjunctive_constraints(
    expr: &Expr,
    target_var: &str,
) -> (Vec<ScalarRangeConstraint>, Option<Expr>) {
    if expr_may_raise_static_error(expr) {
        return (Vec::new(), Some(expr.clone()));
    }

    // 迭代栈展开顶层 `Expr::And(a, b)`（左先右后有序收集）
    let mut work: Vec<&Expr> = vec![expr];
    let mut flat: Vec<&Expr> = Vec::new();
    while let Some(cur) = work.pop() {
        if let Expr::And(l, r) = cur {
            work.push(r);
            work.push(l);
        } else {
            flat.push(cur);
        }
    }

    let mut constraints = Vec::new();
    let mut residual_parts: Vec<Expr> = Vec::new();
    for item in flat {
        if let Some(c) = try_extract_single_constraint(item, target_var) {
            constraints.push(c);
        } else {
            residual_parts.push(item.clone());
        }
    }

    let residual = residual_parts
        .into_iter()
        .reduce(|acc, r| Expr::And(Box::new(acc), Box::new(r)));
    (constraints, residual)
}

fn try_extract_single_constraint(expr: &Expr, target_var: &str) -> Option<ScalarRangeConstraint> {
    let (op, lhs, rhs) = match expr {
        Expr::Lt(l, r) => (RangeCmpOp::Lt, l.as_ref(), r.as_ref()),
        Expr::Le(l, r) => (RangeCmpOp::Le, l.as_ref(), r.as_ref()),
        Expr::Gt(l, r) => (RangeCmpOp::Gt, l.as_ref(), r.as_ref()),
        Expr::Ge(l, r) => (RangeCmpOp::Ge, l.as_ref(), r.as_ref()),
        Expr::Eq(l, r) => (RangeCmpOp::Eq, l.as_ref(), r.as_ref()),
        _ => return None,
    };

    if matches!(lhs, Expr::Variable(v) if v.0 == target_var) {
        if let Some(bound) = parse_scalar_bound(rhs) {
            return Some(ScalarRangeConstraint {
                op,
                bound,
                expr: expr.clone(),
            });
        }
    }
    if matches!(rhs, Expr::Variable(v) if v.0 == target_var) {
        if let Some(bound) = parse_scalar_bound(lhs) {
            return Some(ScalarRangeConstraint {
                op: op.flip(),
                bound,
                expr: expr.clone(),
            });
        }
    }
    None
}

fn is_parser_zero_integer(expr: &Expr) -> bool {
    let Expr::Term(Term::Literal(l)) = expr else {
        return false;
    };
    l.lang.is_none()
        && l.dir.is_none()
        && l.lexical == "0"
        && l.datatype.as_ref().is_some_and(|d| d.0 == XSD_INTEGER)
}

pub(crate) fn negate_const(bound: RangeBoundConst) -> Option<RangeBoundConst> {
    match bound {
        RangeBoundConst::Int(i) => Some(RangeBoundConst::Int(-i)),
        RangeBoundConst::Dec(d) => {
            let zero = Decimal::from_bigint(BigInt::from(0));
            Some(RangeBoundConst::Dec(zero.sub(&d)))
        }
        RangeBoundConst::Dbl(f) => Some(RangeBoundConst::Dbl(-f)),
        RangeBoundConst::Bool(_) | RangeBoundConst::Dt(_) => None,
    }
}

/// 解析合法规范标量常量边界（支持 parser 一元负号 `Expr::Sub("0"^^xsd:integer, rhs)`）。
pub(crate) fn parse_scalar_bound(expr: &Expr) -> Option<RangeBoundConst> {
    if let Expr::Sub(lhs, rhs) = expr {
        if is_parser_zero_integer(lhs) {
            return parse_scalar_bound(rhs).and_then(negate_const);
        }
        return None;
    }

    let Expr::Term(Term::Literal(l)) = expr else {
        return None;
    };
    if l.lang.is_some() || l.dir.is_some() {
        return None;
    }
    let dt = l.datatype.as_ref()?.0.as_str();
    let lex = l.lexical.trim();
    match dt {
        XSD_BOOLEAN => match lex {
            "true" => Some(RangeBoundConst::Bool(true)),
            "false" => Some(RangeBoundConst::Bool(false)),
            _ => None,
        },
        XSD_INTEGER => {
            if !is_integer_lexical(lex) {
                return None;
            }
            let normalized = lex.strip_prefix('+').unwrap_or(lex);
            BigInt::parse_bytes(normalized.as_bytes(), 10).map(RangeBoundConst::Int)
        }
        XSD_DECIMAL => Decimal::parse(lex).map(RangeBoundConst::Dec),
        XSD_DOUBLE => parse_xsd_double_lexical(lex).map(RangeBoundConst::Dbl),
        XSD_DATETIME => {
            let parsed = DateTime::parse(lex)?;
            parsed.tz.as_ref()?;
            parsed.to_epoch_micros_i128().map(RangeBoundConst::Dt)
        }
        _ => None,
    }
}

fn parse_xsd_double_lexical(lex: &str) -> Option<f64> {
    match lex {
        "NaN" => return Some(f64::NAN),
        "INF" | "+INF" => return Some(f64::INFINITY),
        "-INF" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let b = lex.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut i = if matches!(b[0], b'+' | b'-') { 1 } else { 0 };
    let mut saw_digit = false;
    while i < b.len() && b[i].is_ascii_digit() {
        saw_digit = true;
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            saw_digit = true;
            i += 1;
        }
    }
    if !saw_digit {
        return None;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        i += 1;
        if i < b.len() && matches!(b[i], b'+' | b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    lex.parse::<f64>().ok()
}

/// 根据谓词实际存在类别掩码 `tags` 编译整组约束为 `{ outer, inner }` 段集合。
pub(crate) fn compile_constraints(
    constraints: &[ScalarRangeConstraint],
    tags: PredObjectTagMask,
) -> ActiveRangeSegments {
    let mut outer = Vec::new();
    let mut inner = Vec::new();

    if tags.has_dict {
        outer.push((0x0000_0000_0000_0000, 0x9FFF_FFFF_FFFF_FFFF));
        outer.push((0xF000_0000_0000_0000, 0xFFFF_FFFF_FFFF_FFFF));
    }

    let mut run_family =
        |init: FamilyInterval, proj: &dyn Fn(&ScalarRangeConstraint) -> FamilyInterval| {
            let mut acc = init;
            for c in constraints {
                acc = acc.intersect(proj(c));
                if acc.outer.is_none() {
                    break;
                }
            }
            if let Some(o) = acc.outer {
                outer.push(o);
            }
            if let Some(i) = acc.inner {
                inner.push(i);
            }
        };

    if tags.has_bool {
        run_family(
            FamilyInterval::exact(INLINE_BOOL_FALSE_ID, INLINE_BOOL_TRUE_ID),
            &project_bool_family,
        );
    }
    if tags.has_int {
        run_family(
            FamilyInterval::exact(INLINE_INT_MIN_ID, INLINE_INT_MAX_ID),
            &project_int_family,
        );
    }
    if tags.has_dec {
        run_family(
            FamilyInterval::exact(INLINE_DEC_MIN_ID, INLINE_DEC_MAX_ID),
            &project_dec_family,
        );
    }
    if tags.has_dbl {
        run_family(
            FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID),
            &project_dbl_family,
        );
    }
    if tags.has_dt {
        run_family(
            FamilyInterval::exact(INLINE_DT_MIN_ID, INLINE_DT_MAX_ID),
            &project_dt_family,
        );
    }

    ActiveRangeSegments {
        outer: merge_sorted_segments(outer),
        inner: merge_sorted_segments(inner),
    }
}

fn project_bool_family(c: &ScalarRangeConstraint) -> FamilyInterval {
    match &c.bound {
        RangeBoundConst::Bool(b) => match (c.op, *b) {
            (RangeCmpOp::Lt, false) => FamilyInterval::empty(),
            (RangeCmpOp::Lt, true) => {
                FamilyInterval::exact(INLINE_BOOL_FALSE_ID, INLINE_BOOL_FALSE_ID)
            }
            (RangeCmpOp::Le, false) => {
                FamilyInterval::exact(INLINE_BOOL_FALSE_ID, INLINE_BOOL_FALSE_ID)
            }
            (RangeCmpOp::Le, true) => {
                FamilyInterval::exact(INLINE_BOOL_FALSE_ID, INLINE_BOOL_TRUE_ID)
            }
            (RangeCmpOp::Gt, false) => {
                FamilyInterval::exact(INLINE_BOOL_TRUE_ID, INLINE_BOOL_TRUE_ID)
            }
            (RangeCmpOp::Gt, true) => FamilyInterval::empty(),
            (RangeCmpOp::Ge, false) => {
                FamilyInterval::exact(INLINE_BOOL_FALSE_ID, INLINE_BOOL_TRUE_ID)
            }
            (RangeCmpOp::Ge, true) => {
                FamilyInterval::exact(INLINE_BOOL_TRUE_ID, INLINE_BOOL_TRUE_ID)
            }
            (RangeCmpOp::Eq, false) => {
                FamilyInterval::exact(INLINE_BOOL_FALSE_ID, INLINE_BOOL_FALSE_ID)
            }
            (RangeCmpOp::Eq, true) => {
                FamilyInterval::exact(INLINE_BOOL_TRUE_ID, INLINE_BOOL_TRUE_ID)
            }
        },
        // 跨族 <, <=, >, >= 在 `cmp_terms` 回落至 Term 规范序，入 Shell 复核；= 跨族恒 false
        _ => match c.op {
            RangeCmpOp::Eq => FamilyInterval::empty(),
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::shell(INLINE_BOOL_FALSE_ID, INLINE_BOOL_TRUE_ID)
            }
        },
    }
}

fn project_signed_bigint_window<F>(
    op: RangeCmpOp,
    val: &BigInt,
    min_bound: i64,
    max_bound: i64,
    encode: F,
) -> FamilyInterval
where
    F: Fn(i64) -> Option<u64>,
{
    let min_b = BigInt::from(min_bound);
    let max_b = BigInt::from(max_bound);
    let one = BigInt::from(1);
    let (lo_b, hi_b) = match op {
        RangeCmpOp::Lt => {
            if *val <= min_b {
                return FamilyInterval::empty();
            }
            (min_b, max_b.min(val - &one))
        }
        RangeCmpOp::Le => {
            if *val < min_b {
                return FamilyInterval::empty();
            }
            (min_b, max_b.min(val.clone()))
        }
        RangeCmpOp::Gt => {
            if *val >= max_b {
                return FamilyInterval::empty();
            }
            (min_b.max(val + &one), max_b)
        }
        RangeCmpOp::Ge => {
            if *val > max_b {
                return FamilyInterval::empty();
            }
            (min_b.max(val.clone()), max_b)
        }
        RangeCmpOp::Eq => {
            if *val < min_b || *val > max_b {
                return FamilyInterval::empty();
            }
            (val.clone(), val.clone())
        }
    };
    if lo_b > hi_b {
        return FamilyInterval::empty();
    }
    let lo_i = i64::try_from(&lo_b).ok();
    let hi_i = i64::try_from(&hi_b).ok();
    match (lo_i.and_then(&encode), hi_i.and_then(&encode)) {
        (Some(lo_id), Some(hi_id)) => FamilyInterval::exact(lo_id, hi_id),
        _ => FamilyInterval::empty(),
    }
}

fn project_int_family(c: &ScalarRangeConstraint) -> FamilyInterval {
    match &c.bound {
        RangeBoundConst::Int(b) => project_signed_bigint_window(
            c.op,
            b,
            INLINE_SIGNED_MIN,
            INLINE_SIGNED_MAX,
            encode_inline_i64,
        ),
        RangeBoundConst::Dec(d) => {
            // 数学 floor(d) 作为精确整边界
            let f_dec = d.floor();
            let f_big = f_dec.trunc_int();
            let is_exact_int = Decimal::from_bigint(f_big.clone()).cmp_dec(d) == Ordering::Equal;
            if is_exact_int {
                return project_signed_bigint_window(
                    c.op,
                    &f_big,
                    INLINE_SIGNED_MIN,
                    INLINE_SIGNED_MAX,
                    encode_inline_i64,
                );
            }
            // 非整小数：f_big < d < f_big + 1
            match c.op {
                RangeCmpOp::Eq => FamilyInterval::empty(),
                RangeCmpOp::Lt | RangeCmpOp::Le => project_signed_bigint_window(
                    RangeCmpOp::Le,
                    &f_big,
                    INLINE_SIGNED_MIN,
                    INLINE_SIGNED_MAX,
                    encode_inline_i64,
                ),
                RangeCmpOp::Gt | RangeCmpOp::Ge => project_signed_bigint_window(
                    RangeCmpOp::Ge,
                    &(f_big + BigInt::from(1)),
                    INLINE_SIGNED_MIN,
                    INLINE_SIGNED_MAX,
                    encode_inline_i64,
                ),
            }
        }
        RangeBoundConst::Dbl(f) => project_int_dbl(c.op, *f),
        RangeBoundConst::Bool(_) | RangeBoundConst::Dt(_) => match c.op {
            RangeCmpOp::Eq => FamilyInterval::empty(),
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::shell(INLINE_INT_MIN_ID, INLINE_INT_MAX_ID)
            }
        },
    }
}

/// `0xB` vs `f64`：`while lo <= hi`（至多 61 轮精确整数二分），覆盖 `I_MIN..=I_MAX` 全值域与 `f64` 台阶
fn project_int_dbl(op: RangeCmpOp, raw_f: f64) -> FamilyInterval {
    if raw_f.is_nan() {
        return FamilyInterval::empty();
    }
    let f = if raw_f == 0.0 { 0.0 } else { raw_f };
    if f == f64::INFINITY {
        return match op {
            RangeCmpOp::Lt | RangeCmpOp::Le => {
                FamilyInterval::exact(INLINE_INT_MIN_ID, INLINE_INT_MAX_ID)
            }
            RangeCmpOp::Gt | RangeCmpOp::Ge | RangeCmpOp::Eq => FamilyInterval::empty(),
        };
    }
    if f == f64::NEG_INFINITY {
        return match op {
            RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::exact(INLINE_INT_MIN_ID, INLINE_INT_MAX_ID)
            }
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Eq => FamilyInterval::empty(),
        };
    }

    let find_first = |pred: &dyn Fn(i64) -> bool| -> Option<i64> {
        let mut lo = INLINE_SIGNED_MIN;
        let mut hi = INLINE_SIGNED_MAX;
        let mut ans = None;
        while lo <= hi {
            let mid = lo + ((hi - lo) >> 1);
            if pred(mid) {
                ans = Some(mid);
                hi = mid - 1;
            } else {
                lo = mid + 1;
            }
        }
        ans
    };

    let find_last = |pred: &dyn Fn(i64) -> bool| -> Option<i64> {
        let mut lo = INLINE_SIGNED_MIN;
        let mut hi = INLINE_SIGNED_MAX;
        let mut ans = None;
        while lo <= hi {
            let mid = lo + ((hi - lo) >> 1);
            if pred(mid) {
                ans = Some(mid);
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        ans
    };

    let bounds = match op {
        RangeCmpOp::Lt => find_last(&|m| (m as f64) < f).map(|h| (INLINE_SIGNED_MIN, h)),
        RangeCmpOp::Le => find_last(&|m| (m as f64) <= f).map(|h| (INLINE_SIGNED_MIN, h)),
        RangeCmpOp::Gt => find_first(&|m| (m as f64) > f).map(|l| (l, INLINE_SIGNED_MAX)),
        RangeCmpOp::Ge => find_first(&|m| (m as f64) >= f).map(|l| (l, INLINE_SIGNED_MAX)),
        RangeCmpOp::Eq => {
            let l_opt = find_first(&|m| (m as f64) >= f);
            let h_opt = find_last(&|m| (m as f64) <= f);
            match (l_opt, h_opt) {
                (Some(l), Some(h)) if l <= h && (l as f64) == f => Some((l, h)),
                _ => None,
            }
        }
    };

    match bounds.and_then(|(lo, hi)| Some((encode_inline_i64(lo)?, encode_inline_i64(hi)?))) {
        Some((lo_id, hi_id)) => FamilyInterval::exact(lo_id, hi_id),
        None => FamilyInterval::empty(),
    }
}

fn project_dec_family(c: &ScalarRangeConstraint) -> FamilyInterval {
    match &c.bound {
        RangeBoundConst::Int(b) => {
            let scaled = b * BigInt::from(1_000_000i64);
            project_signed_bigint_window(
                c.op,
                &scaled,
                INLINE_SIGNED_MIN,
                INLINE_SIGNED_MAX,
                encode_inline_decimal_scaled,
            )
        }
        RangeBoundConst::Dec(d) => {
            let million = Decimal::from_bigint(BigInt::from(1_000_000i64));
            let scaled_dec = d.mul(&million);
            // 数学向下取整：负数不可向零截断
            let k_dec = scaled_dec.floor();
            let k_big = k_dec.trunc_int();
            let is_exact_grid = k_dec.cmp_dec(&scaled_dec) == Ordering::Equal;
            if is_exact_grid {
                return project_signed_bigint_window(
                    c.op,
                    &k_big,
                    INLINE_SIGNED_MIN,
                    INLINE_SIGNED_MAX,
                    encode_inline_decimal_scaled,
                );
            }
            match c.op {
                RangeCmpOp::Eq => FamilyInterval::empty(),
                RangeCmpOp::Lt | RangeCmpOp::Le => project_signed_bigint_window(
                    RangeCmpOp::Le,
                    &k_big,
                    INLINE_SIGNED_MIN,
                    INLINE_SIGNED_MAX,
                    encode_inline_decimal_scaled,
                ),
                RangeCmpOp::Gt | RangeCmpOp::Ge => project_signed_bigint_window(
                    RangeCmpOp::Ge,
                    &(k_big + BigInt::from(1)),
                    INLINE_SIGNED_MIN,
                    INLINE_SIGNED_MAX,
                    encode_inline_decimal_scaled,
                ),
            }
        }
        RangeBoundConst::Dbl(f) => project_dec_dbl(c.op, *f),
        RangeBoundConst::Bool(_) | RangeBoundConst::Dt(_) => match c.op {
            RangeCmpOp::Eq => FamilyInterval::empty(),
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::shell(INLINE_DEC_MIN_ID, INLINE_DEC_MAX_ID)
            }
        },
    }
}

#[inline]
fn next_up_f64(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(1);
    }
    let bits = x.to_bits();
    f64::from_bits(if x > 0.0 { bits + 1 } else { bits - 1 })
}

#[inline]
fn next_down_f64(x: f64) -> f64 {
    -next_up_f64(-x)
}

#[inline]
fn prev_f64_n(mut x: f64, n: u32) -> f64 {
    for _ in 0..n {
        x = next_down_f64(x);
    }
    x
}

#[inline]
fn next_f64_n(mut x: f64, n: u32) -> f64 {
    for _ in 0..n {
        x = next_up_f64(x);
    }
    x
}

#[inline]
fn cmp_f64_holds(lhs: f64, rhs: f64, op: RangeCmpOp) -> bool {
    match op {
        RangeCmpOp::Lt => lhs < rhs,
        RangeCmpOp::Le => lhs <= rhs,
        RangeCmpOp::Gt => lhs > rhs,
        RangeCmpOp::Ge => lhs >= rhs,
        RangeCmpOp::Eq => lhs == rhs,
    }
}

#[derive(Clone, Copy)]
enum DecGridBound {
    BelowMin,
    InRange(i64),
    AboveMax,
}

#[inline]
fn classify_dec_scaled_ceil_plus1(v: f64) -> DecGridBound {
    if v >= 1e12 {
        return DecGridBound::AboveMax;
    }
    if v <= -1e12 {
        return DecGridBound::BelowMin;
    }
    let s = (v * 1_000_000.0).ceil() as i64 + 1;
    if s < INLINE_SIGNED_MIN {
        DecGridBound::BelowMin
    } else if s > INLINE_SIGNED_MAX {
        DecGridBound::AboveMax
    } else {
        DecGridBound::InRange(s)
    }
}

#[inline]
fn classify_dec_scaled_floor_minus1(v: f64) -> DecGridBound {
    if v >= 1e12 {
        return DecGridBound::AboveMax;
    }
    if v <= -1e12 {
        return DecGridBound::BelowMin;
    }
    let s = (v * 1_000_000.0).floor() as i64 - 1;
    if s < INLINE_SIGNED_MIN {
        DecGridBound::BelowMin
    } else if s > INLINE_SIGNED_MAX {
        DecGridBound::AboveMax
    } else {
        DecGridBound::InRange(s)
    }
}

/// `0xC` vs `f64`：`±4 ULP` 安全包络 `Outer/Inner/Shell`，严格校验 `Inner` 端与 `0 < |f| < 2^-63` 不越 `0`
fn project_dec_dbl(op: RangeCmpOp, raw_f: f64) -> FamilyInterval {
    if raw_f.is_nan() {
        return FamilyInterval::empty();
    }
    let f = if raw_f == 0.0 { 0.0 } else { raw_f };
    if f == f64::INFINITY {
        return match op {
            RangeCmpOp::Lt | RangeCmpOp::Le => {
                FamilyInterval::exact(INLINE_DEC_MIN_ID, INLINE_DEC_MAX_ID)
            }
            RangeCmpOp::Gt | RangeCmpOp::Ge | RangeCmpOp::Eq => FamilyInterval::empty(),
        };
    }
    if f == f64::NEG_INFINITY {
        return match op {
            RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::exact(INLINE_DEC_MIN_ID, INLINE_DEC_MAX_ID)
            }
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Eq => FamilyInterval::empty(),
        };
    }

    let mut f_lo = prev_f64_n(f, 4);
    let mut f_hi = next_f64_n(f, 4);
    // 守卫 `0 < abs(f) < 2^-63` 不跨零
    if f > 0.0 && f_lo <= 0.0 {
        f_lo = f64::from_bits(1);
    }
    if f < 0.0 && f_hi >= 0.0 {
        f_hi = -f64::from_bits(1);
    }

    match op {
        RangeCmpOp::Lt | RangeCmpOp::Le => {
            let outer_hi = match classify_dec_scaled_ceil_plus1(f_hi) {
                DecGridBound::BelowMin => return FamilyInterval::empty(),
                DecGridBound::AboveMax => INLINE_SIGNED_MAX,
                DecGridBound::InRange(s) => s,
            };
            let outer = (
                INLINE_DEC_MIN_ID,
                encode_inline_decimal_scaled(outer_hi).unwrap(),
            );
            let inner_hi_cand = match classify_dec_scaled_floor_minus1(f_lo) {
                DecGridBound::BelowMin => None,
                DecGridBound::AboveMax => Some(outer_hi),
                DecGridBound::InRange(s) => Some(s.min(outer_hi)),
            };
            let inner = inner_hi_cand
                .filter(|&hi| cmp_f64_holds(inline_dec_as_f64_exact(hi), f, op))
                .and_then(encode_inline_decimal_scaled)
                .map(|hi_id| (INLINE_DEC_MIN_ID, hi_id));
            FamilyInterval::new(Some(outer), inner)
        }
        RangeCmpOp::Gt | RangeCmpOp::Ge => {
            let outer_lo = match classify_dec_scaled_floor_minus1(f_lo) {
                DecGridBound::AboveMax => return FamilyInterval::empty(),
                DecGridBound::BelowMin => INLINE_SIGNED_MIN,
                DecGridBound::InRange(s) => s,
            };
            let outer = (
                encode_inline_decimal_scaled(outer_lo).unwrap(),
                INLINE_DEC_MAX_ID,
            );
            let inner_lo_cand = match classify_dec_scaled_ceil_plus1(f_hi) {
                DecGridBound::AboveMax => None,
                DecGridBound::BelowMin => Some(outer_lo),
                DecGridBound::InRange(s) => Some(s.max(outer_lo)),
            };
            let inner = inner_lo_cand
                .filter(|&lo| cmp_f64_holds(inline_dec_as_f64_exact(lo), f, op))
                .and_then(encode_inline_decimal_scaled)
                .map(|lo_id| (lo_id, INLINE_DEC_MAX_ID));
            FamilyInterval::new(Some(outer), inner)
        }
        RangeCmpOp::Eq => {
            let lo = match classify_dec_scaled_floor_minus1(f_lo) {
                DecGridBound::AboveMax => return FamilyInterval::empty(),
                DecGridBound::BelowMin => INLINE_SIGNED_MIN,
                DecGridBound::InRange(s) => s,
            };
            let hi = match classify_dec_scaled_ceil_plus1(f_hi) {
                DecGridBound::BelowMin => return FamilyInterval::empty(),
                DecGridBound::AboveMax => INLINE_SIGNED_MAX,
                DecGridBound::InRange(s) => s,
            };
            if lo > hi {
                return FamilyInterval::empty();
            }
            match (
                encode_inline_decimal_scaled(lo),
                encode_inline_decimal_scaled(hi),
            ) {
                (Some(lo_id), Some(hi_id)) => FamilyInterval::shell(lo_id, hi_id),
                _ => FamilyInterval::empty(),
            }
        }
    }
}

fn project_dbl_family(c: &ScalarRangeConstraint) -> FamilyInterval {
    let f = match &c.bound {
        RangeBoundConst::Dbl(v) => *v,
        RangeBoundConst::Int(b) => {
            let v = Decimal::from_bigint(b.clone()).as_f64();
            if v.is_nan() {
                return FamilyInterval::shell(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID);
            }
            v
        }
        RangeBoundConst::Dec(d) => {
            let v = d.as_f64();
            if v.is_nan() {
                return FamilyInterval::shell(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID);
            }
            v
        }
        RangeBoundConst::Bool(_) | RangeBoundConst::Dt(_) => {
            return match c.op {
                RangeCmpOp::Eq => FamilyInterval::empty(),
                RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Gt | RangeCmpOp::Ge => {
                    FamilyInterval::shell(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)
                }
            };
        }
    };
    project_dbl_with_f64(c.op, f)
}

/// `0xD` 全半区间/中心算法：涵盖 `NaN`/`-0.0`/`±INF`、有限 `abs(f) >= 2^64`、
/// 严拆负零缝隙 (`-2^-63 < f < 0`) 与正零缝隙 (`0 < f < 2^-63`)，以及 `prev/next_valid_double_id` 空边界。
fn project_dbl_with_f64(op: RangeCmpOp, raw_f: f64) -> FamilyInterval {
    if raw_f.is_nan() {
        return FamilyInterval::empty();
    }
    let f = if raw_f == 0.0 { 0.0 } else { raw_f };
    if f == f64::INFINITY {
        return match op {
            RangeCmpOp::Lt | RangeCmpOp::Le => {
                FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)
            }
            RangeCmpOp::Gt | RangeCmpOp::Ge | RangeCmpOp::Eq => FamilyInterval::empty(),
        };
    }
    if f == f64::NEG_INFINITY {
        return match op {
            RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)
            }
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Eq => FamilyInterval::empty(),
        };
    }

    if let Some(id) = encode_inline_f64(f) {
        return match op {
            RangeCmpOp::Lt => match prev_valid_double_id(id) {
                Some(p) => FamilyInterval::exact(INLINE_DBL_MIN_ID, p),
                None => FamilyInterval::empty(),
            },
            RangeCmpOp::Le => FamilyInterval::exact(INLINE_DBL_MIN_ID, id),
            RangeCmpOp::Gt => match next_valid_double_id(id) {
                Some(n) => FamilyInterval::exact(n, INLINE_DBL_MAX_ID),
                None => FamilyInterval::empty(),
            },
            RangeCmpOp::Ge => FamilyInterval::exact(id, INLINE_DBL_MAX_ID),
            RangeCmpOp::Eq => FamilyInterval::exact(id, id),
        };
    }

    // 有限但不在 0xD 定义域内：分 4 段（<= -2^64 / 负零缝隙 / 正零缝隙 / >= +2^64）
    const TWO_POW_NEG_63: f64 = f64::from_bits((1023u64 - 63) << 52);
    if f < -TWO_POW_NEG_63 {
        // f <= -2^64 (< D_MIN_VAL)
        match op {
            RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)
            }
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Eq => FamilyInterval::empty(),
        }
    } else if f < 0.0 {
        // 负零缝隙：-2^-63 < f < 0
        match op {
            RangeCmpOp::Lt | RangeCmpOp::Le => {
                FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_NEG_SUB_ZERO_ID)
            }
            RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::exact(INLINE_DBL_ZERO_ID, INLINE_DBL_MAX_ID)
            }
            RangeCmpOp::Eq => FamilyInterval::empty(),
        }
    } else if f < TWO_POW_NEG_63 {
        // 正零缝隙：0 < f < 2^-63
        match op {
            RangeCmpOp::Lt | RangeCmpOp::Le => {
                FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_ZERO_ID)
            }
            RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::exact(INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_MAX_ID)
            }
            RangeCmpOp::Eq => FamilyInterval::empty(),
        }
    } else {
        // f >= +2^64 (> D_MAX_VAL)
        match op {
            RangeCmpOp::Lt | RangeCmpOp::Le => {
                FamilyInterval::exact(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)
            }
            RangeCmpOp::Gt | RangeCmpOp::Ge | RangeCmpOp::Eq => FamilyInterval::empty(),
        }
    }
}

fn project_dt_family(c: &ScalarRangeConstraint) -> FamilyInterval {
    let RangeBoundConst::Dt(us) = &c.bound else {
        return match c.op {
            RangeCmpOp::Eq => FamilyInterval::empty(),
            RangeCmpOp::Lt | RangeCmpOp::Le | RangeCmpOp::Gt | RangeCmpOp::Ge => {
                FamilyInterval::shell(INLINE_DT_MIN_ID, INLINE_DT_MAX_ID)
            }
        };
    };
    let min_us = INLINE_DT_MIN_US as i128;
    let max_us = INLINE_DT_MAX_US as i128;
    let (lo_us, hi_us) = match c.op {
        RangeCmpOp::Lt => {
            if *us <= min_us {
                return FamilyInterval::empty();
            }
            (min_us, max_us.min(*us - 1))
        }
        RangeCmpOp::Le => {
            if *us < min_us {
                return FamilyInterval::empty();
            }
            (min_us, max_us.min(*us))
        }
        RangeCmpOp::Gt => {
            if *us >= max_us {
                return FamilyInterval::empty();
            }
            (min_us.max(*us + 1), max_us)
        }
        RangeCmpOp::Ge => {
            if *us > max_us {
                return FamilyInterval::empty();
            }
            (min_us.max(*us), max_us)
        }
        RangeCmpOp::Eq => {
            if *us < min_us || *us > max_us {
                return FamilyInterval::empty();
            }
            (*us, *us)
        }
    };
    if lo_us > hi_us {
        return FamilyInterval::empty();
    }
    let (Ok(lo_i), Ok(hi_i)) = (i64::try_from(lo_us), i64::try_from(hi_us)) else {
        return FamilyInterval::empty();
    };
    match (
        encode_inline_datetime_us(lo_i),
        encode_inline_datetime_us(hi_i),
    ) {
        (Some(lo_id), Some(hi_id)) => FamilyInterval::exact(lo_id, hi_id),
        _ => FamilyInterval::empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::Variable;
    use rena_rdf::inline_term::{decode_inline_i64, INLINE_INT_MAX_ID, INLINE_INT_MIN_ID};
    use rena_rdf::term::{Literal, NamedNode};

    fn lit(lex: &str, dt: &str) -> Expr {
        Expr::Term(Term::Literal(Literal {
            lexical: lex.to_string(),
            datatype: Some(NamedNode::new(dt)),
            lang: None,
            dir: None,
        }))
    }

    fn dbl_tags() -> PredObjectTagMask {
        PredObjectTagMask {
            has_dbl: true,
            ..Default::default()
        }
    }

    fn int_tags() -> PredObjectTagMask {
        PredObjectTagMask {
            has_int: true,
            ..Default::default()
        }
    }

    fn dec_tags() -> PredObjectTagMask {
        PredObjectTagMask {
            has_dec: true,
            ..Default::default()
        }
    }

    #[test]
    fn parses_canonical_bounds_and_parser_unary_negation() {
        assert_eq!(
            parse_scalar_bound(&lit("true", XSD_BOOLEAN)),
            Some(RangeBoundConst::Bool(true))
        );
        assert_eq!(parse_scalar_bound(&lit("1", XSD_BOOLEAN)), None);
        assert_eq!(parse_scalar_bound(&lit("inf", XSD_DOUBLE)), None);
        assert_eq!(
            parse_scalar_bound(&lit("2026-01-01T00:00:00", XSD_DATETIME)),
            None
        );
        assert!(matches!(
            parse_scalar_bound(&lit("2026-01-01T01:00:00+01:00", XSD_DATETIME)),
            Some(RangeBoundConst::Dt(_))
        ));

        let neg_expr = Expr::Sub(
            Box::new(lit("0", XSD_INTEGER)),
            Box::new(lit("42", XSD_INTEGER)),
        );
        assert_eq!(
            parse_scalar_bound(&neg_expr),
            Some(RangeBoundConst::Int(BigInt::from(-42)))
        );

        let non_parser_sub = Expr::Sub(
            Box::new(lit("0.0", XSD_DECIMAL)),
            Box::new(lit("42", XSD_INTEGER)),
        );
        assert_eq!(parse_scalar_bound(&non_parser_sub), None);
    }

    #[test]
    fn extract_conjuncts_rejects_static_error_expressions_and_flips_lhs_consts() {
        let o = || Box::new(Expr::Variable(Variable("o".to_string())));
        let e = Expr::And(
            Box::new(Expr::Lt(Box::new(lit("10", XSD_INTEGER)), o())),
            Box::new(Expr::Ne(o(), Box::new(lit("NaN", XSD_DOUBLE)))),
        );
        let (cs, res) = extract_conjunctive_constraints(&e, "o");
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].op, RangeCmpOp::Gt);
        assert_eq!(cs[0].bound, RangeBoundConst::Int(BigInt::from(10)));
        assert!(matches!(res, Some(Expr::Ne(..))));

        let static_err_expr = Expr::And(
            Box::new(Expr::Gt(o(), Box::new(lit("10", XSD_INTEGER)))),
            Box::new(Expr::FunctionCall {
                iri: NamedNode::new("http://example.org/unknownFn"),
                args: vec![*o()],
            }),
        );
        let (cs2, res2) = extract_conjunctive_constraints(&static_err_expr, "o");
        assert!(cs2.is_empty());
        assert_eq!(res2, Some(static_err_expr));
    }

    #[test]
    fn d_family_signed_zero_gaps_out_of_domain_and_empty_extremes() {
        let neg_tiny = f64::from_bits(0x8000_0000_0000_0000 | ((1023u64 - 64) << 52)); // -2^-64
        let pos_tiny = f64::from_bits((1023u64 - 64) << 52); // +2^-64
        let neg_two_pow_64 = -18446744073709551616.0_f64;
        let pos_two_pow_64 = 18446744073709551616.0_f64;

        let compile_dbl = |op, f| {
            let c = ScalarRangeConstraint {
                op,
                bound: RangeBoundConst::Dbl(f),
                expr: lit("0.0E0", XSD_DOUBLE),
            };
            compile_constraints(&[c], dbl_tags())
        };

        // -2^-64 负零缝隙
        assert_eq!(
            compile_dbl(RangeCmpOp::Lt, neg_tiny).inner,
            vec![(INLINE_DBL_MIN_ID, INLINE_DBL_NEG_SUB_ZERO_ID)]
        );
        assert_eq!(
            compile_dbl(RangeCmpOp::Le, neg_tiny).inner,
            vec![(INLINE_DBL_MIN_ID, INLINE_DBL_NEG_SUB_ZERO_ID)]
        );
        assert_eq!(
            compile_dbl(RangeCmpOp::Gt, neg_tiny).inner,
            vec![(INLINE_DBL_ZERO_ID, INLINE_DBL_MAX_ID)]
        );
        assert_eq!(
            compile_dbl(RangeCmpOp::Ge, neg_tiny).inner,
            vec![(INLINE_DBL_ZERO_ID, INLINE_DBL_MAX_ID)]
        );
        assert!(compile_dbl(RangeCmpOp::Eq, neg_tiny).outer.is_empty());

        // +2^-64 正零缝隙
        assert_eq!(
            compile_dbl(RangeCmpOp::Lt, pos_tiny).inner,
            vec![(INLINE_DBL_MIN_ID, INLINE_DBL_ZERO_ID)]
        );
        assert_eq!(
            compile_dbl(RangeCmpOp::Le, pos_tiny).inner,
            vec![(INLINE_DBL_MIN_ID, INLINE_DBL_ZERO_ID)]
        );
        assert_eq!(
            compile_dbl(RangeCmpOp::Gt, pos_tiny).inner,
            vec![(INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_MAX_ID)]
        );
        assert_eq!(
            compile_dbl(RangeCmpOp::Ge, pos_tiny).inner,
            vec![(INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_MAX_ID)]
        );
        assert!(compile_dbl(RangeCmpOp::Eq, pos_tiny).outer.is_empty());

        // 有限域外 ±2^64
        assert_eq!(
            compile_dbl(RangeCmpOp::Lt, pos_two_pow_64).inner,
            vec![(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)]
        );
        assert!(compile_dbl(RangeCmpOp::Gt, pos_two_pow_64).outer.is_empty());
        assert_eq!(
            compile_dbl(RangeCmpOp::Ge, neg_two_pow_64).inner,
            vec![(INLINE_DBL_MIN_ID, INLINE_DBL_MAX_ID)]
        );
        assert!(compile_dbl(RangeCmpOp::Le, neg_two_pow_64).outer.is_empty());

        // prev(D_MIN) / next(D_MAX) 空边界
        let d_min_val = -(18446744073709551616.0_f64 - 2048.0_f64);
        let d_max_val = 18446744073709551616.0_f64 - 2048.0_f64;
        assert!(compile_dbl(RangeCmpOp::Lt, d_min_val).outer.is_empty());
        assert!(compile_dbl(RangeCmpOp::Gt, d_max_val).outer.is_empty());

        // 0xD = Int(1) 中心命中
        let eq_int1 = ScalarRangeConstraint {
            op: RangeCmpOp::Eq,
            bound: RangeBoundConst::Int(BigInt::from(1)),
            expr: lit("1", XSD_INTEGER),
        };
        let segs = compile_constraints(&[eq_int1], dbl_tags());
        assert_eq!(
            segs.inner,
            vec![(0xDC00_0000_0000_0000, 0xDC00_0000_0000_0000)]
        );
    }

    #[test]
    fn b_family_61_step_binary_search_covers_extremes_and_plateaus() {
        // Blocker-2 反例：576460752303423500 (`<=`) 必须命中 I_MAX
        let segs_max = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Le,
                bound: RangeBoundConst::Dbl(576_460_752_303_423_500.0),
                expr: lit("5.764607523034235E17", XSD_DOUBLE),
            }],
            int_tags(),
        );
        assert_eq!(segs_max.inner, vec![(INLINE_INT_MIN_ID, INLINE_INT_MAX_ID)]);

        // 下界 I_MIN = -2^59
        let i_min_f = INLINE_SIGNED_MIN as f64;
        let segs_min = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Ge,
                bound: RangeBoundConst::Dbl(i_min_f),
                expr: lit("-5.764607523034235E17", XSD_DOUBLE),
            }],
            int_tags(),
        );
        assert_eq!(segs_min.inner, vec![(INLINE_INT_MIN_ID, INLINE_INT_MAX_ID)]);

        // 2^58 平台 [-16, +32] 等值区间完整覆盖
        let p258 = (1i64 << 58) as f64;
        let eq_plateau = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Eq,
                bound: RangeBoundConst::Dbl(p258),
                expr: lit("2.8823037615171174E17", XSD_DOUBLE),
            }],
            int_tags(),
        );
        let (lo_id, hi_id) = eq_plateau.inner[0];
        let lo = decode_inline_i64(lo_id).unwrap();
        let hi = decode_inline_i64(hi_id).unwrap();
        assert_eq!(lo, (1i64 << 58) - 16);
        assert_eq!(hi, (1i64 << 58) + 32);
    }

    #[test]
    fn c_family_negative_floor_and_cmax_tail_shell() {
        // 负非网格小数 -0.0000012 -> floor(-1.2) = -2
        let neg_non_grid = Decimal::parse("-0.0000012").unwrap();
        let segs = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Le,
                bound: RangeBoundConst::Dec(neg_non_grid),
                expr: lit("-0.0000012", XSD_DECIMAL),
            }],
            dec_tags(),
        );
        assert_eq!(
            segs.inner,
            vec![(INLINE_DEC_MIN_ID, encode_inline_decimal_scaled(-2).unwrap())]
        );

        // f = prev_f64(as_f64(C_MAX)): Outer 触 C_MAX 但 Inner 必须 < C_MAX 保留尾部 Shell
        let cmax_f = inline_dec_as_f64_exact(INLINE_SIGNED_MAX);
        let f = next_down_f64(cmax_f);
        let cmax_tail = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Le,
                bound: RangeBoundConst::Dbl(f),
                expr: lit("0.0E0", XSD_DOUBLE),
            }],
            dec_tags(),
        );
        assert_eq!(cmax_tail.outer[0].1, INLINE_DEC_MAX_ID);
        assert!(cmax_tail.inner[0].1 < INLINE_DEC_MAX_ID);
    }

    #[test]
    fn cross_family_and_dict_shell_preservation() {
        let mixed = PredObjectTagMask {
            has_dict: true,
            has_bool: true,
            has_int: true,
            ..Default::default()
        };
        let segs = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Gt,
                bound: RangeBoundConst::Int(BigInt::from(5)),
                expr: lit("5", XSD_INTEGER),
            }],
            mixed,
        );
        // 布尔与词典进入 Outer（紧邻时合并为闭区间）但不进入 Inner
        assert!(segs
            .outer
            .iter()
            .any(|&(lo, hi)| lo <= INLINE_BOOL_FALSE_ID && INLINE_BOOL_TRUE_ID <= hi));
        assert!(segs
            .outer
            .iter()
            .any(|&(lo, hi)| lo <= 0xF000_0000_0000_0000 && hi == 0xFFFF_FFFF_FFFF_FFFF));
        assert!(!segs.is_in_inner(INLINE_BOOL_TRUE_ID));
        assert!(!segs.is_in_inner(0x10));
        assert!(segs.is_in_inner(encode_inline_i64(6).unwrap()));

        // `=` 时非匹配内联族被排除出 Outer
        let segs_eq = compile_constraints(
            &[ScalarRangeConstraint {
                op: RangeCmpOp::Eq,
                bound: RangeBoundConst::Int(BigInt::from(5)),
                expr: lit("5", XSD_INTEGER),
            }],
            mixed,
        );
        assert!(!segs_eq
            .outer
            .iter()
            .any(|&(lo, hi)| lo <= INLINE_BOOL_FALSE_ID && INLINE_BOOL_FALSE_ID <= hi));
    }
}
