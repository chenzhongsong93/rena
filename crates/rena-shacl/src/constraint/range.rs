//! XSD 值域比较器（ADR-F5；T2 先行供 lessThan 族，T3 追加 min/maxIn/Exclusive 求值）

use crate::shape::XSD;
use rena_rdf::term::{Literal, Term};
use std::cmp::Ordering;

/// 数值族判定：Some(true)=整数精确族（含 boolean 0/1），Some(false)=f64 族，None=非数值
/// 批 R T6-B3（ADR-R11）：数值族判定单源下沉 rena_rdf::value_cmp；
/// boolean 为 range 面特有口径（词法 0/1 参与整数比较）保留本地
fn numeric_family(dt: &str) -> Option<bool> {
    if rena_rdf::value_cmp::is_integer_family(dt) {
        return Some(true);
    }
    if rena_rdf::value_cmp::is_numeric_family(dt) {
        return Some(false);
    }
    if is_boolean(dt) {
        return Some(true);
    }
    None
}

fn is_boolean(dt: &str) -> bool {
    dt.strip_prefix(XSD) == Some("boolean")
}

fn bool_lex(l: &str) -> Option<i128> {
    match l {
        "true" | "1" => Some(1),
        "false" | "0" => Some(0),
        _ => None,
    }
}

/// 整数词法（boolean 按 0/1；其余委托 value_cmp::parse_numeric 族内解析——
/// 批 R T6-B3：超 i128 合法整数不再误判 ill-typed，Debt #15③ 关联面修复）
fn int_lex_big(dt: &str, l: &str) -> Option<rena_rdf::value_cmp::NumLex> {
    if is_boolean(dt) {
        return bool_lex(l).map(rena_rdf::value_cmp::NumLex::Int);
    }
    rena_rdf::value_cmp::parse_numeric(dt, l)
}

fn is_string_family(dt: &str) -> bool {
    dt.strip_prefix(XSD) == Some("string")
}

fn is_datetime_family(dt: &str) -> bool {
    matches!(
        dt.strip_prefix(XSD),
        Some("dateTime") | Some("date") | Some("dateTimeStamp")
    )
}

/// 派生整数类型值域上下界（I7：byte/short/int/long 及 unsigned*/nonNegative 等族；
/// "300"^^xsd:byte 溢出判 ill-typed——datatype-ill-formed-data.ttl 实证三值：
/// "300"^^xsd:byte（ill-typed，值域溢出）/ "c"^^xsd:byte（ill-typed，词法非法）/
/// "55"^^xsd:integer（合法））
/// 批 R T6-B3：值域判定下沉 value_cmp::int_range_ok（BigInt 精确——
/// 超 i128 整数按值域精确判定，Debt #15③ 残余面关闭）
fn int_range_ok(dt: &str, v: &rena_rdf::value_cmp::NumLex) -> bool {
    rena_rdf::value_cmp::int_range_ok(dt, v)
}

/// ill-typed 判定（词法不能按 datatype 解析、或派生整数类型值域溢出；
/// datatype 约束判违例用，详设 §3.3.10）。
/// 批 R T6-B2（Debt #15④ 清偿）：dateTime 族词法非法归一入本面——单源
/// rena-rdf DateTime::parse 严格 ISO 子集判定；range 比较侧原 parse_xsd_datetime
/// None → 违例口径不变（同效，判定面归一）
pub(crate) fn is_ill_typed(l: &Literal) -> bool {
    let Some(dt) = &l.datatype else { return false };
    match numeric_family(&dt.0) {
        Some(true) => match int_lex_big(&dt.0, &l.lexical) {
            Some(v) => !int_range_ok(&dt.0, &v),
            None => true,
        },
        // decimal 精确解析（长小数不再经 f64 误判面）；float/double 词法 f64 判定
        Some(false) => rena_rdf::value_cmp::parse_numeric(&dt.0, &l.lexical).is_none(),
        // dateTime 族：词法非法 → ill-typed（rena-rdf 单源严格解析；
        // tz 缺席非词法非法——比较面 indeterminate 语义不动）
        None => {
            is_datetime_family(&dt.0) && rena_rdf::datetime::DateTime::parse(&l.lexical).is_none()
        }
    }
}

/// 值域比较：Some(Ordering)=可比较；None=非字面量/跨族/ill-typed/时区 indeterminate
/// （调用侧产违例——spec §4.3.1/§4.5.3，C2；不再跳过记 INFO）
pub(crate) fn compare_terms(a: &Term, b: &Term) -> Option<Ordering> {
    let (Term::Literal(la), Term::Literal(lb)) = (a, b) else {
        return None;
    };
    compare_literals(la, lb)
}

/// 字面量值域比较（ADR-F5：整数族 i128 精确 / 余 f64 / 字符串码位序 /
/// dateTime 时区感知——tz 齐全比 UTC 瞬时、缺 tz indeterminate，C2）
pub(crate) fn compare_literals(la: &Literal, lb: &Literal) -> Option<Ordering> {
    if la.lang.is_some() || lb.lang.is_some() {
        return None; // 语言字面量不可比较
    }
    // ill-typed（含派生整数值域溢出）不可比较 → None（调用侧产违例，C2 统一口径）
    if is_ill_typed(la) || is_ill_typed(lb) {
        return None;
    }
    let default_dt = crate::shape::xsd_nn("string");
    let da = la.datatype.as_ref().unwrap_or(&default_dt).0.as_str();
    let db = lb.datatype.as_ref().unwrap_or(&default_dt).0.as_str();
    match (numeric_family(da), numeric_family(db)) {
        (Some(_), Some(_)) => {
            // 批 R T6-B3（ADR-R11，Debt #15③ 清偿）：数值比较下沉 rena-rdf
            // value_cmp 四层精确面（Int i128/Big/Dec 定点/Float；跨亚族提升内置）——
            // 旧「非全整数 → f64 回落」精度失真面关闭。boolean 词法 0/1 预处理
            // （range 面特有口径保留）
            let la_lex;
            let lb_lex;
            let (la_eff, lb_eff) = if is_boolean(da) || is_boolean(db) {
                la_lex = if is_boolean(da) {
                    bool_lex(&la.lexical)?.to_string()
                } else {
                    la.lexical.clone()
                };
                lb_lex = if is_boolean(db) {
                    bool_lex(&lb.lexical)?.to_string()
                } else {
                    lb.lexical.clone()
                };
                (&la_lex, &lb_lex)
            } else {
                (&la.lexical, &lb.lexical)
            };
            let (da_eff, db_eff) = (
                if is_boolean(da) {
                    "http://www.w3.org/2001/XMLSchema#integer"
                } else {
                    da
                },
                if is_boolean(db) {
                    "http://www.w3.org/2001/XMLSchema#integer"
                } else {
                    db
                },
            );
            rena_rdf::value_cmp::compare_numeric_lex(da_eff, la_eff, db_eff, lb_eff)
        }
        (None, None) => {
            if is_string_family(da) && is_string_family(db) {
                Some(la.lexical.cmp(&lb.lexical))
            } else if is_datetime_family(da) && is_datetime_family(db) {
                // 时区感知（C2/minInclusive-003 背书）：两侧 tz 齐全比 UTC 瞬时；
                // 任一侧缺 tz → indeterminate → None（调用侧产违例）；
                // 词法非法 → None（同口径）
                let ta = parse_xsd_datetime(&la.lexical)?;
                let tb = parse_xsd_datetime(&lb.lexical)?;
                match (ta.tz_offset_min, tb.tz_offset_min) {
                    (Some(za), Some(zb)) => Some(ta.to_utc_seconds(za).cmp(&tb.to_utc_seconds(zb))),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None, // 跨族不可比较
    }
}

/// xs:dateTime 词法解析产物（v1 最小实现：`YYYY-MM-DDThh:mm:ss(.f+)?(Z|±hh:mm)?`）
struct XsdDateTime {
    /// 日期序数（简化儒略日，仅用于相对比较）
    jday: i64,
    /// 日内秒（小数秒截断——已登记简化）
    secs: i64,
    /// 时区偏移（分钟；Z=0；缺省 → 比较时 indeterminate）
    tz_offset_min: Option<i64>,
}

impl XsdDateTime {
    /// UTC 瞬时（秒序；tz 齐全才可调用）。
    /// 秒级精度（批 F T2 质量评审 Minor1 修复：原分钟级 secs/60 整除会把同分钟内
    /// 不同时刻判等）；小数秒仍在解析期截断——已登记简化保留
    fn to_utc_seconds(&self, off_min: i64) -> i64 {
        self.jday * 24 * 3600 + self.secs - off_min * 60
    }
}

/// xs:dateTime 词法解析；非法词法 → None（调用侧按不可比较 → 违例，C2）
fn parse_xsd_datetime(lex: &str) -> Option<XsdDateTime> {
    let (date_part, rest) = lex.split_once('T')?;
    let mut dp = date_part.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // 时区后缀：Z 或 ±hh:mm；无后缀 → None（indeterminate）
    let (time_part, tz) = if let Some(t) = rest.strip_suffix('Z') {
        (t, Some(0))
    } else if let Some(i) = rest.rfind(['+', '-']) {
        if i == 0 {
            return None;
        }
        let (oh, om) = rest[i + 1..].split_once(':')?;
        let sign: i64 = if rest.as_bytes()[i] == b'-' { -1 } else { 1 };
        let v = sign * (oh.parse::<i64>().ok()? * 60 + om.parse::<i64>().ok()?);
        (&rest[..i], Some(v))
    } else {
        (rest, None)
    };
    let time_part = time_part.split('.').next()?; // 小数秒截断（已登记简化）
    let mut tp = time_part.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let s: i64 = tp.next()?.parse().ok()?;
    if h > 23 || mi > 59 || s > 60 {
        return None;
    }
    // 简化儒略日（Fliegel-Van Flandern），仅用于相对比较
    let jday = (1461 * (y + 4800 + (mo - 14) / 12)) / 4
        + (367 * (mo - 2 - 12 * ((mo - 14) / 12))) / 12
        - (3 * ((y + 4900 + (mo - 14) / 12) / 100)) / 4
        + d
        - 32075;
    Some(XsdDateTime {
        jday,
        secs: h * 3600 + mi * 60 + s,
        tz_offset_min: tz,
    })
}

// ---------------------------------------------------------------------------
// T3 追加：range 四组件求值（不可比较/ill-typed → 该值产违例，spec §4.3.1，C2）
// ---------------------------------------------------------------------------

use super::{Constraint, ConstraintInput};
use crate::engine::EvalCx;
use crate::report::ValidationResult;

/// min/maxInclusive/Exclusive 求值（_cx 保留分派签名一致性；不可比较即违例后不再消费 WARN 通道）
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    _cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let (param, check): (&Term, fn(Ordering) -> bool) = match c {
        Constraint::MinInclusive(t) => (t, |o| o != Ordering::Less),
        Constraint::MaxInclusive(t) => (t, |o| o != Ordering::Greater),
        Constraint::MinExclusive(t) => (t, |o| o == Ordering::Greater),
        Constraint::MaxExclusive(t) => (t, |o| o == Ordering::Less),
        _ => unreachable!("range 分派臂之外的组件"),
    };
    let mut out = Vec::new();
    for v in input.value_nodes {
        match compare_terms(v, param) {
            Some(ord) if !check(ord) => out.push(ValidationResult::for_shape(
                input.shape,
                input.focus,
                Some(v.clone()),
                c.component(),
            )),
            // 不可比较/ill-typed/时区 indeterminate → 该值产违例，非跳过
            // （spec §4.3.1，minInclusive-002/003 期望全违例背书，C2）
            None => out.push(ValidationResult::for_shape(
                input.shape,
                input.focus,
                Some(v.clone()),
                c.component(),
            )),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::term::NamedNode;

    fn dt(lex: &str) -> Literal {
        Literal {
            lexical: lex.into(),
            datatype: Some(NamedNode::new(format!("{XSD}dateTime"))),
            lang: None,
            dir: None,
        }
    }

    // 覆盖:批 F T2 质量评审 Minor1（dateTime 比较秒级精度——同分钟内不同时刻不得判等，
    // 原分钟级 secs/60 整除会把 00:00:10 与 00:00:40 都截到第 0 分钟判 Equal）
    #[test]
    fn datetime_compare_seconds_precision() {
        let a = dt("2024-01-01T00:00:10Z");
        let b = dt("2024-01-01T00:00:40Z");
        assert_eq!(compare_literals(&a, &b), Some(Ordering::Less));
        assert_eq!(compare_literals(&b, &a), Some(Ordering::Greater));
        assert_eq!(
            compare_literals(&a, &dt("2024-01-01T00:00:10Z")),
            Some(Ordering::Equal)
        );
        // 时区偏移换算保持分钟级参数、内部折秒：+01:00 的 01:00:10 即 UTC 00:00:10
        assert_eq!(
            compare_literals(&dt("2024-01-01T01:00:10+01:00"), &a),
            Some(Ordering::Equal)
        );
    }
}
