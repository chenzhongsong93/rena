//! xsd:dateTime 词法解析（批 J T1，ADR-J3：摄入/查询共用，防两侧词法口径分叉）
//!
//! ISO 8601 子集：`-?YYYY-MM-DDTHH:MM:SS(.fff)?(Z|±HH:MM)?`。
//! 支撑：日期函数族（NOW/YEAR/MONTH/DAY/HOURS/MINUTES/SECONDS/TIMEZONE/TZ）与
//! 日期比较。不占 cast 6 名额（ADR-J3 注记：cast 6 = boolean/decimal/double/
//! float/integer/string；W3C cast 子套件无 dateTime 用例）。
//!
//! 口径（批 J T1 实测校准，写死为模块契约）：
//! - 日期函数族按**词法本地分量**取值——HOURS('2010-12-21T15:38:02-08:00') → 15
//!   （不转 UTC；W3C functions#hours-01 d2/d3 锚：23:59:00Z → 23）；
//! - TZ 返回时区词法原样（"Z"/"+05:30"/"-08:00"，无时区 → 空串）；
//! - TIMEZONE 按时区偏移输出 xsd:dayTimeDuration（Z/+00:00 → PT0S，
//!   -08:00 → -PT8H；无时区 → 错误——W3C functions#timezone-01 d4 期望无绑定）；
//! - SECONDS 含小数秒，结果为 xsd:decimal（积分量词法不带小数点）。

/// 时区（xsd:dateTime 词法中的时区分量）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeZone {
    /// 相对 UTC 的偏移分钟数（含符号；Z = 0）
    pub offset_minutes: i32,
    /// 时区词法原样（"Z" / "+05:30" / "-08:00"）
    pub lexical: String,
}

/// xsd:dateTime 词法解析结果（分量 + 时区）
#[derive(Debug, Clone, PartialEq)]
pub struct DateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    /// 秒（含小数秒，如 13.815）
    pub second: f64,
    /// 时区：None = 无时区
    pub tz: Option<TimeZone>,
}

impl DateTime {
    /// 解析 xsd:dateTime 词法（严格 ISO 8601 子集；非法 → None，不 panic）
    pub fn parse(s: &str) -> Option<DateTime> {
        let b = s.as_bytes();
        let mut pos = 0usize;
        let n = b.len();

        // 年份：可选 '-' + 至少 4 位数字（宽年份放宽接受 4 位以上）
        let sign = if pos < n && b[pos] == b'-' {
            pos += 1;
            -1i32
        } else {
            1
        };
        let year_start = pos;
        while pos < n && b[pos].is_ascii_digit() {
            pos += 1;
        }
        let year_len = pos - year_start;
        if year_len < 4 {
            return None;
        }
        let year: i32 = s[year_start..pos].parse::<i32>().ok()? * sign;
        // 其余分量严格两位数字
        let two = |b: &[u8], pos: &mut usize| -> Option<u32> {
            if *pos + 2 > b.len() || !b[*pos].is_ascii_digit() || !b[*pos + 1].is_ascii_digit() {
                return None;
            }
            let v = (b[*pos] - b'0') as u32 * 10 + (b[*pos + 1] - b'0') as u32;
            *pos += 2;
            Some(v)
        };
        let expect = |b: &[u8], pos: &mut usize, c: u8| -> Option<()> {
            if *pos < b.len() && b[*pos] == c {
                *pos += 1;
                Some(())
            } else {
                None
            }
        };

        expect(b, &mut pos, b'-')?;
        let month = two(b, &mut pos)?;
        expect(b, &mut pos, b'-')?;
        let day = two(b, &mut pos)?;
        expect(b, &mut pos, b'T')?;
        let hour = two(b, &mut pos)?;
        expect(b, &mut pos, b':')?;
        let minute = two(b, &mut pos)?;
        expect(b, &mut pos, b':')?;
        let second_i = two(b, &mut pos)?;
        // 小数秒（可选，至少一位数字）
        let mut second = second_i as f64;
        if pos < n && b[pos] == b'.' {
            pos += 1;
            let frac_start = pos;
            let mut frac_len = 0;
            while pos < n && b[pos].is_ascii_digit() {
                pos += 1;
                frac_len += 1;
            }
            if frac_len == 0 {
                return None;
            }
            second += s[frac_start..pos].parse::<f64>().ok()? / 10f64.powi(frac_len);
        }
        // 时区（可选）：Z 或 ±HH:MM
        let mut tz = None;
        if pos < n {
            let tz_pos = pos;
            if b[pos] == b'Z' {
                pos += 1;
                tz = Some(TimeZone {
                    offset_minutes: 0,
                    lexical: "Z".into(),
                });
            } else if b[pos] == b'+' || b[pos] == b'-' {
                let tz_sign: i32 = if b[pos] == b'-' { -1 } else { 1 };
                pos += 1;
                let th = two(b, &mut pos)?;
                expect(b, &mut pos, b':')?;
                let tm = two(b, &mut pos)?;
                // xsd 时区上限 ±14:00
                if th > 14 || tm > 59 || (th == 14 && tm != 0) {
                    return None;
                }
                tz = Some(TimeZone {
                    offset_minutes: tz_sign * (th as i32 * 60 + tm as i32),
                    lexical: s[tz_pos..pos].to_string(),
                });
            } else {
                return None;
            }
        }
        if pos != n {
            return None;
        }
        // 范围校验（月/日/时/分；秒 ≤ 60 含闰秒）
        // 日历合法性（批 J T1 评审修复 B-M-1）：月天数表 + 闰年规则——
        // 2011-02-29 拒、2010-04-31 拒、2012-02-29 收、2000-02-29 收、
        // 1900-02-29 拒（公历闰年：%4==0 且（%100!=0 或 %400==0）；
        // 年 0 = 公元前 1 年，proleptic Gregorian 同规则）
        if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
            return None;
        }
        if hour > 23 || minute > 59 || second > 60.0 {
            return None;
        }
        Some(DateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            tz,
        })
    }

    /// 当前 UTC 时刻的 DateTime（NOW() 支撑；精度到秒）
    ///
    /// 批 AG（ADR-AG2）：wasm32-unknown-unknown 无 OS 时钟（SystemTime::now
    /// 运行时 panic——Node 冒烟实证）——wasm 臂 NOW() 退化为 Unix 纪元
    /// **定值 1970-01-01T00:00:00Z**（确定性求值，嵌入式/客户端形态可接受；
    /// 台账 batchAG §3 登记；原生目标行为逐字不变）
    pub fn now_utc() -> DateTime {
        #[cfg(target_arch = "wasm32")]
        {
            DateTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0.0,
                tz: Some(TimeZone {
                    offset_minutes: 0,
                    lexical: "Z".into(),
                }),
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::time::{SystemTime, UNIX_EPOCH};
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
            let rem = secs.rem_euclid(86_400);
            DateTime {
                year,
                month,
                day,
                hour: (rem / 3600) as u32,
                minute: ((rem % 3600) / 60) as u32,
                second: (rem % 60) as f64,
                tz: Some(TimeZone {
                    offset_minutes: 0,
                    lexical: "Z".into(),
                }),
            }
        }
    }

    /// 规范词法（NOW() 输出形态：YYYY-MM-DDTHH:MM:SSZ）
    pub fn to_lexical(&self) -> String {
        let sec = self.second as u64;
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            self.year, self.month, self.day, self.hour, self.minute, sec
        )
    }

    /// 瞬时值（epoch 微秒，批 Q2 / ADR-Q2-3，Debt #6 dateTime 值比较用）：
    /// civil→days（days_from_civil）+ 时分秒 − tz 偏移；**无 tz 按 UTC**（钉档
    /// 披露口径）；小数秒四舍五入至微秒。闰秒词法（:60）按下一分钟等值处理
    /// （比较/等值语境无害——同词法同值、序关系保持）；超 `i64` 范围时饱和不 panic
    pub fn to_epoch_micros(&self) -> i64 {
        match self.to_epoch_micros_i128() {
            Some(v) if v > i64::MAX as i128 => i64::MAX,
            Some(v) if v < i64::MIN as i128 => i64::MIN,
            Some(v) => v as i64,
            None => {
                if self.second.is_sign_negative() {
                    i64::MIN
                } else {
                    i64::MAX
                }
            }
        }
    }

    /// 无溢出精确微秒求值（支持 `±300000` 年等超出 `i64` 跨度之日期；非有限或超大秒返回 `None`）
    pub fn to_epoch_micros_i128(&self) -> Option<i128> {
        if !self.second.is_finite() || self.second.abs() > 1e15 {
            return None;
        }
        let days = days_from_civil(self.year, self.month, self.day) as i128;
        let tz_secs = self
            .tz
            .as_ref()
            .map(|t| t.offset_minutes as i128 * 60)
            .unwrap_or(0);
        let secs = days * 86_400 + self.hour as i128 * 3_600 + self.minute as i128 * 60 - tz_secs;
        let sec_us = (self.second * 1_000_000.0).round() as i128;
        Some(secs * 1_000_000 + sec_us)
    }

    /// 检查 `i64` 范围内瞬时值（溢出 `i64` 或非有限秒返回 `None`）
    pub fn to_epoch_micros_checked(&self) -> Option<i64> {
        i64::try_from(self.to_epoch_micros_i128()?).ok()
    }
}

/// 公历 → 儒略日（Howard Hinnant days_from_civil 算法，civil_from_days 之逆）
/// 先扩至 `i64` 再执行 `if m <= 2 { y -= 1 }`，防止 `year == i32::MIN` 下溢
pub(crate) fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let mut y = y as i64;
    if m <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12; // Mar=0 .. Feb=11
    let doy = (153 * mp as i64 + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 公历某月天数（批 J T1 评审修复 B-M-1：月天数表 + 闰年；年 0 = 公元前 1 年，
/// proleptic Gregorian 同规则——0 % 400 == 0 → 闰）
pub(crate) fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0, // 调用方已校验 month ∈ 1..=12
    }
}

/// 儒略日 → 公历（Howard Hinnant civil_from_days 算法）
pub(crate) fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y } as i32, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 覆盖:ADR-J3 词法解析（合法形态）
    #[test]
    fn parse_valid_forms() {
        let d = DateTime::parse("2010-06-21T11:28:01Z").unwrap();
        assert_eq!(d.year, 2010);
        assert_eq!(d.month, 6);
        assert_eq!(d.day, 21);
        assert_eq!(d.hour, 11);
        assert_eq!(d.minute, 28);
        assert_eq!(d.second, 1.0);
        assert_eq!(d.tz.as_ref().unwrap().offset_minutes, 0);
        assert_eq!(d.tz.as_ref().unwrap().lexical, "Z");

        let d = DateTime::parse("2010-12-21T15:38:02-08:00").unwrap();
        assert_eq!(d.hour, 15);
        assert_eq!(d.tz.as_ref().unwrap().offset_minutes, -480);
        assert_eq!(d.tz.as_ref().unwrap().lexical, "-08:00");

        // 无时区 + 小数秒
        let d = DateTime::parse("2011-02-01T01:02:03.815").unwrap();
        assert_eq!(d.tz, None);
        assert!((d.second - 3.815).abs() < 1e-9);

        // 正时区
        let d = DateTime::parse("2011-01-10T14:45:13+05:30").unwrap();
        assert_eq!(d.tz.as_ref().unwrap().offset_minutes, 330);
    }

    // 覆盖:ADR-J3 词法拒绝（畸形形态不 panic）
    #[test]
    fn parse_rejects_malformed() {
        for bad in [
            "2010-13-01T00:00:00Z",      // 月 13
            "2010-06-32T00:00:00Z",      // 日 32
            "2010-06-21T24:00:00Z",      // 时 24
            "2010-06-21T00:60:00Z",      // 分 60
            "2010-06-21T00:00:61Z",      // 秒 61
            "2010-06-21",                // 缺时间
            "2010-06-21T00:00:00",       // 合法（无时区）
            "2010-06-21T00:00:00X",      // 非法时区
            "2010-6-21T00:00:00Z",       // 月单数字
            "2010-06-21T00:00:00+15:00", // 时区 15 超限
            "abc",
            "",
        ] {
            // 最后两条确属非法；"2010-06-21T00:00:00" 无时区为合法形态，单列断言
            if bad == "2010-06-21T00:00:00" {
                assert!(DateTime::parse(bad).is_some(), "{bad} 应合法");
            } else {
                assert!(DateTime::parse(bad).is_none(), "{bad} 应被拒绝");
            }
        }
    }

    // 覆盖:ADR-Q2-3 瞬时值（批 Q2 T3）：epoch 微秒——零点锚、tz 偏移、无 tz=UTC
    // 口径、跨时区同瞬时等值、微秒精度、闰年日界
    #[test]
    fn epoch_micros_value_instant() {
        assert_eq!(
            DateTime::parse("1970-01-01T00:00:00Z")
                .unwrap()
                .to_epoch_micros(),
            0
        );
        assert_eq!(
            DateTime::parse("2010-06-21T12:00:00+05:30")
                .unwrap()
                .to_epoch_micros(),
            DateTime::parse("2010-06-21T06:30:00Z")
                .unwrap()
                .to_epoch_micros()
        );
        assert_eq!(
            DateTime::parse("2010-06-21T11:28:01")
                .unwrap()
                .to_epoch_micros(),
            DateTime::parse("2010-06-21T11:28:01Z")
                .unwrap()
                .to_epoch_micros()
        );
        assert!(
            DateTime::parse("2010-06-21T00:00:00.000001Z")
                .unwrap()
                .to_epoch_micros()
                > DateTime::parse("2010-06-21T00:00:00Z")
                    .unwrap()
                    .to_epoch_micros()
        );
        assert!(
            DateTime::parse("2012-02-29T23:59:59Z")
                .unwrap()
                .to_epoch_micros()
                < DateTime::parse("2012-03-01T00:00:00Z")
                    .unwrap()
                    .to_epoch_micros()
        );
    }

    // 覆盖:ADR-J3 NOW 支撑（当前 UTC 词法可回解析）
    #[test]
    fn now_utc_roundtrip() {
        let d = DateTime::now_utc();
        let lex = d.to_lexical();
        let back = DateTime::parse(&lex).unwrap();
        assert_eq!(back.year, d.year);
        assert_eq!(back.month, d.month);
        assert_eq!(back.day, d.day);
        assert_eq!(back.tz.as_ref().unwrap().offset_minutes, 0);
    }

    // 覆盖:批 J T1 评审修复 B-M-1（日历合法性：每月天数 + 闰年规则）
    // 红绿证据：红步 = 本函数旧校验仅 1..=31，2011-02-29/2010-04-31 均被接受
    // （红）；修复后按月份天数表 + 闰年拒非法、收合法
    #[test]
    fn calendar_validity_month_days_and_leap_year() {
        // 拒：非法日历（旧校验放行 → 红）
        for bad in [
            "2011-02-29T00:00:00Z", // 平年 2 月 29
            "2010-04-31T00:00:00Z", // 4 月无 31 日
            "2011-04-31T00:00:00Z", // 4 月无 31 日
            "2011-06-31T00:00:00Z", // 6 月无 31 日
            "2011-09-31T00:00:00Z", // 9 月无 31 日
            "2011-11-31T00:00:00Z", // 11 月无 31 日
            "1900-02-29T00:00:00Z", // 世纪平年（%100==0 且 %400!=0）
            "2011-00-01T00:00:00Z", // 月 0
            "2011-13-01T00:00:00Z", // 月 13
            "2011-01-00T00:00:00Z", // 日 0
        ] {
            assert!(DateTime::parse(bad).is_none(), "{bad} 应被拒绝");
        }
        // 收：合法日历（含闰年边界）
        for good in [
            "2012-02-29T00:00:00Z", // 闰年 2 月 29
            "2000-02-29T00:00:00Z", // 世纪闰年（%400==0）
            "2011-02-28T00:00:00Z", // 平年 2 月 28
            "2011-04-30T00:00:00Z", // 小月最后一天
            "2011-01-31T00:00:00Z", // 大月最后一天
            "0000-02-29T00:00:00Z", // 年 0（公元前 1 年）闰年
        ] {
            assert!(DateTime::parse(good).is_some(), "{good} 应合法");
        }
    }

    #[test]
    fn issue151_private_calendar_and_full_proleptic_gregorian_sweep() {
        // 私有 days_from_civil 在 i32::MIN 下零下溢 panic
        let d_min_jan = days_from_civil(i32::MIN, 1, 1);
        let d_min_feb = days_from_civil(i32::MIN, 2, 28);
        assert_eq!(d_min_feb - d_min_jan, 58);
        assert_eq!(days_in_month(0, 2), 29);

        // 全遍历 0000-01-01 ..= 9999-12-31 共 3,652,425 天严格连续往返
        let start = days_from_civil(0, 1, 1);
        let end = days_from_civil(9999, 12, 31);
        assert_eq!(end - start + 1, 3_652_425);
        for d in start..=end {
            let (y, m, day) = civil_from_days(d);
            assert!((0..=9999).contains(&y));
            assert!(day >= 1 && day <= days_in_month(y, m));
            assert_eq!(days_from_civil(y, m, day), d);
        }
    }
}
