//! 谓语宾语 Top-K Heavy Hitter（Space-Saving）与 `v7` 内联标量直方图（Issue `#146`）。
//! 零全表字典解码、纯整型与固定容量蓄水池抽样、零 OS/FS 依赖（支持 `wasm32`）。

use core::hash::Hash;
use rena_rdf::datetime::DateTime;
use rena_rdf::dict::{
    term_id_top_nibble, INLINE_TAG_DATETIME, INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE,
    INLINE_TAG_INTEGER,
};
use rena_rdf::inline_term::{
    decode_inline_f64, encode_inline_datetime_us, encode_inline_decimal_scaled, encode_inline_f64,
    encode_inline_i64, encode_inline_term_id, INLINE_DBL_MAX_ID, INLINE_DBL_MIN_ID,
    INLINE_DBL_NEG_SUB_ZERO_ID, INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_ZERO_ID, XSD_DATETIME,
    XSD_DECIMAL, XSD_DOUBLE, XSD_INTEGER,
};
use rena_rdf::term::Term;

pub const STATS_MCV_K: usize = 32;
pub const STATS_HIST_RESERVOIR: usize = 128;
pub const STATS_HIST_BUCKETS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMcvEntry {
    pub term: Term,
    pub count: u64,
    pub error: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineRangeHistogram {
    pub tag: u8,
    pub count: u64,
    pub min_id: u64,
    pub max_id: u64,
    pub quantiles: Vec<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PredicateObjectSketch {
    pub mcv: Vec<ObjectMcvEntry>,
    pub inline_histograms: Vec<InlineRangeHistogram>,
}

/// 泛型 Space-Saving Top-K 追踪器（元组 `(key, count, error)`；`DiskGraph` 用 `u64`，`MemoryGraph` 用 `&Term`）。
#[derive(Debug, Clone)]
pub struct RawSpaceSaving<K> {
    slots: Vec<(K, u64, u64)>,
}

impl<K: Eq + Hash> Default for RawSpaceSaving<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash> RawSpaceSaving<K> {
    #[inline]
    pub fn new() -> Self {
        Self { slots: Vec::new() }
    }

    #[inline]
    pub fn observe(&mut self, key: K) {
        for slot in &mut self.slots {
            if slot.0 == key {
                slot.1 = slot.1.saturating_add(1);
                return;
            }
        }
        if self.slots.len() < STATS_MCV_K {
            self.slots.push((key, 1, 0));
            return;
        }
        if let Some(idx) = (0..self.slots.len()).min_by_key(|&i| self.slots[i].1) {
            let min_count = self.slots[idx].1;
            self.slots[idx] = (key, min_count.saturating_add(1), min_count);
        }
    }

    /// 按 `(count desc, error asc)` 收敛并裁剪确保 `sum(count) <= total`。
    pub fn into_sorted_entries(mut self, total: u64) -> Vec<(K, u64, u64)> {
        self.slots
            .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        let mut rem = total;
        let mut out = Vec::with_capacity(self.slots.len());
        for (key, count, error) in self.slots {
            let c = count.min(rem);
            if c == 0 {
                break;
            }
            rem = rem.saturating_sub(c);
            out.push((key, c, error.min(c)));
        }
        out
    }
}

#[derive(Debug, Clone)]
struct FamilyAccum {
    tag: u8,
    count: u64,
    min_id: u64,
    max_id: u64,
    rng: u64,
    samples: Vec<u64>,
}

impl FamilyAccum {
    fn new(tag: u8) -> Self {
        Self {
            tag,
            count: 0,
            min_id: u64::MAX,
            max_id: 0,
            rng: 0x9E37_79B9_7F4A_7C15 ^ (tag as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9),
            samples: Vec::new(),
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    fn observe(&mut self, id: u64) {
        self.count = self.count.saturating_add(1);
        self.min_id = self.min_id.min(id);
        self.max_id = self.max_id.max(id);
        if self.samples.len() < STATS_HIST_RESERVOIR {
            self.samples.push(id);
        } else {
            let slot = (self.next_u64() % self.count) as usize;
            if slot < STATS_HIST_RESERVOIR {
                self.samples[slot] = id;
            }
        }
    }

    fn finalize(mut self) -> Option<InlineRangeHistogram> {
        if self.count == 0 {
            return None;
        }
        self.samples.sort_unstable();
        let (n, mut quantiles) = (self.samples.len(), vec![self.min_id]);
        let buckets = STATS_HIST_BUCKETS.min(n.max(1));
        if n > 1 && self.min_id < self.max_id {
            for b in 1..buckets {
                quantiles.push(self.samples[(b * (n - 1)) / buckets]);
            }
        }
        quantiles.push(self.max_id);
        Some(InlineRangeHistogram {
            tag: self.tag,
            count: self.count,
            min_id: self.min_id,
            max_id: self.max_id,
            quantiles,
        })
    }
}

/// 惰性内联标量直方图累加器（未遇到 `0xB..=0xE` 时零堆分配）。
#[derive(Debug, Default, Clone)]
pub struct RawInlineSketch {
    families: Option<Box<[FamilyAccum; 4]>>,
}

impl RawInlineSketch {
    #[inline]
    pub fn new() -> Self {
        Self { families: None }
    }

    #[inline]
    pub fn observe(&mut self, id: u64) {
        let tag = term_id_top_nibble(id);
        if !(INLINE_TAG_INTEGER..=INLINE_TAG_DATETIME).contains(&tag) {
            return;
        }
        let arr = self.families.get_or_insert_with(|| {
            Box::new([
                FamilyAccum::new(INLINE_TAG_INTEGER),
                FamilyAccum::new(INLINE_TAG_DECIMAL),
                FamilyAccum::new(INLINE_TAG_DOUBLE),
                FamilyAccum::new(INLINE_TAG_DATETIME),
            ])
        });
        arr[(tag - INLINE_TAG_INTEGER) as usize].observe(id);
    }

    pub fn has_alloc(&self) -> bool {
        self.families.is_some()
    }

    pub fn finalize(self) -> Vec<InlineRangeHistogram> {
        self.families.map_or_else(Vec::new, |arr| {
            arr.into_iter().filter_map(FamilyAccum::finalize).collect()
        })
    }
}

/// 消除 `0xD` 双精度内联编码负零/正零两侧各 `2^52` 非法空隙，映射至紧密 `u64` 序空间。
#[inline]
pub fn dense_d_ordinal(id: u64, snap_up: bool) -> u64 {
    const NEG_END: u64 = INLINE_DBL_NEG_SUB_ZERO_ID - INLINE_DBL_MIN_ID;
    const ZERO_ORD: u64 = NEG_END + 1;
    const POS_START: u64 = ZERO_ORD + 1;
    match id {
        _ if id <= INLINE_DBL_MIN_ID => 0,
        _ if id <= INLINE_DBL_NEG_SUB_ZERO_ID => id - INLINE_DBL_MIN_ID,
        _ if id < INLINE_DBL_ZERO_ID => ZERO_ORD - u64::from(!snap_up),
        _ if id == INLINE_DBL_ZERO_ID => ZERO_ORD,
        _ if id < INLINE_DBL_POS_ABOVE_ZERO_ID => ZERO_ORD + u64::from(snap_up),
        _ if id <= INLINE_DBL_MAX_ID => POS_START + (id - INLINE_DBL_POS_ABOVE_ZERO_ID),
        _ => POS_START + (INLINE_DBL_MAX_ID - INLINE_DBL_POS_ABOVE_ZERO_ID),
    }
}

#[inline]
fn bucket_overlap_fraction(tag: u8, b: (u64, u64), q: (u64, u64), point_frac: f64) -> f64 {
    let ((b_lo, b_hi), (q_lo, q_hi)) = (b, q);
    if b_hi <= b_lo {
        return f64::from(u8::from(q_lo <= b_lo && b_lo <= q_hi));
    }
    if tag == INLINE_TAG_DOUBLE {
        let (b0, b1) = (dense_d_ordinal(b_lo, false), dense_d_ordinal(b_hi, true));
        let (q0, q1) = (dense_d_ordinal(q_lo, true), dense_d_ordinal(q_hi, false));
        if b1 <= b0 || q1 < q0 {
            return 0.0;
        }
        if q0 == q1 {
            return point_frac;
        }
        if let (Ok(bl), Ok(bh), Ok(ql), Ok(qh)) = (
            decode_inline_f64(b_lo),
            decode_inline_f64(b_hi),
            decode_inline_f64(q_lo),
            decode_inline_f64(q_hi),
        ) {
            let span = bh - bl;
            if span.is_finite() && span > 0.0 && qh > ql {
                return ((qh - ql) / span).clamp(point_frac, 1.0);
            }
        }
        return ((q1 - q0) as f64 / (b1 - b0) as f64).clamp(point_frac, 1.0);
    }
    if q_hi <= q_lo {
        return point_frac;
    }
    ((q_hi - q_lo) as f64 / (b_hi - b_lo) as f64).clamp(point_frac, 1.0)
}

impl InlineRangeHistogram {
    /// 估算 `[lo, hi]` 闭区间落在本家族内联值上的期望比例（`[0.0, 1.0]`）。
    pub fn estimate_range_fraction(&self, lo: u64, hi: u64) -> f64 {
        if self.count == 0 || lo > hi || hi < self.min_id || lo > self.max_id {
            return 0.0;
        }
        if lo <= self.min_id && hi >= self.max_id || self.min_id == self.max_id {
            return 1.0;
        }
        let buckets = self.quantiles.len().saturating_sub(1).max(1);
        let point_frac = (buckets as f64 / (self.count.max(1) as f64)).clamp(1e-4, 0.5);
        let mut frac_sum = 0.0f64;
        for w in self.quantiles.windows(2) {
            let (b_lo, b_hi) = (w[0], w[1]);
            let (o_lo, o_hi) = (lo.max(b_lo), hi.min(b_hi));
            if o_lo > o_hi {
                continue;
            }
            if o_lo <= b_lo && o_hi >= b_hi {
                frac_sum += 1.0;
            } else {
                frac_sum +=
                    bucket_overlap_fraction(self.tag, (b_lo, b_hi), (o_lo, o_hi), point_frac);
            }
        }
        (frac_sum / buckets as f64).clamp(0.0, 1.0)
    }
}

/// 为 `MemoryGraph` / `MemStatsProvider` 抽取与 `DiskGraph` 同构的 `0xB..=0xE` 内联 `TermId`
/// （含 `"01"^^xsd:integer`、`"-0.0"^^xsd:double` 等非规范词法标量规范化）。
pub fn encode_inline_term_for_sketch(term: &Term) -> Option<u64> {
    if let Some(id) = encode_inline_term_id(term) {
        return (INLINE_TAG_INTEGER..=INLINE_TAG_DATETIME)
            .contains(&term_id_top_nibble(id))
            .then_some(id);
    }
    let (dt, lex) = match term {
        Term::Literal(l) if l.lang.is_none() && l.dir.is_none() => {
            (l.datatype.as_ref()?.0.as_str(), l.lexical.trim())
        }
        _ => return None,
    };
    match dt {
        XSD_INTEGER => lex.parse::<i64>().ok().and_then(encode_inline_i64),
        XSD_DOUBLE => lex
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| if v == 0.0 { 0.0 } else { v })
            .and_then(encode_inline_f64),
        XSD_DECIMAL => parse_relaxed_decimal_scaled(lex).and_then(encode_inline_decimal_scaled),
        XSD_DATETIME => DateTime::parse(lex)
            .filter(|dtv| dtv.tz.is_some())
            .and_then(|dtv| encode_inline_datetime_us(dtv.to_epoch_micros())),
        _ => None,
    }
}

fn parse_relaxed_decimal_scaled(lex: &str) -> Option<i64> {
    let (neg, body) = match lex.as_bytes().first()? {
        b'-' => (true, &lex[1..]),
        b'+' => (false, &lex[1..]),
        _ => (false, lex),
    };
    let (int_p, frac_p) = body.split_once('.').unwrap_or((body, ""));
    let is_d = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    if (int_p.is_empty() && frac_p.is_empty()) || frac_p.len() > 6 || !is_d(int_p) || !is_d(frac_p)
    {
        return None;
    }
    let whole = if int_p.is_empty() {
        0u64
    } else {
        int_p.parse().ok()?
    };
    let (frac_scaled, _) = frac_p.bytes().fold((0u64, 100_000u64), |(a, m), c| {
        (a + u64::from(c - b'0') * m, m / 10)
    });
    let mag = whole.checked_mul(1_000_000)?.checked_add(frac_scaled)?;
    let lim = (1u64 << 59) + u64::from(neg);
    (mag < lim).then(|| if neg { -(mag as i64) } else { mag as i64 })
}
