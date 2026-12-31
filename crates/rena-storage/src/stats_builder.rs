//! `#192` 有界内存统计累加器：`BoundedDistinctU64`（Exact -> 10-bit HLL）与流式 `RawStatsBuilder`

use crate::dataset::{GraphPredicateStats, PredicateStat};
use crate::error::StorageError;
use crate::stats_sketch::{ObjectMcvEntry, PredicateObjectSketch, RawInlineSketch, RawSpaceSaving};
use rena_rdf::term::{NamedNode, Term};
use std::collections::HashMap;

const EXACT_OBJ_CAP: usize = 16_384;
const HLL_BITS: usize = 10;
const HLL_M: usize = 1 << HLL_BITS;
const HLL_ALPHA: f64 = 0.7213 / (1.0 + 1.079 / (HLL_M as f64));
const MAX_OBJ_MASK_TRACKED: usize = 65_536;

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[derive(Debug, Clone)]
pub(crate) enum BoundedDistinctU64 {
    Exact(HashMap<u64, u8>),
    Hll(Box<[u8; HLL_M]>),
}

impl BoundedDistinctU64 {
    pub(crate) fn new() -> Self {
        Self::Exact(HashMap::new())
    }

    #[inline]
    fn hll_add(regs: &mut [u8; HLL_M], v: u64) {
        let h = splitmix64(v);
        let idx = (h >> (64 - HLL_BITS)) as usize;
        let shifted = h << HLL_BITS;
        let max_rho = (64 - HLL_BITS + 1) as u32;
        let rho = (shifted.leading_zeros().min(64 - HLL_BITS as u32) + 1).min(max_rho) as u8;
        if rho > regs[idx] {
            regs[idx] = rho;
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, v: u64) {
        match self {
            Self::Exact(map) => {
                if let Some(cnt) = map.get_mut(&v) {
                    *cnt = cnt.saturating_add(1).min(3);
                    return;
                }
                if map.len() < EXACT_OBJ_CAP {
                    map.insert(v, 1);
                    return;
                }
                let mut regs = Box::new([0u8; HLL_M]);
                for &x in map.keys() {
                    Self::hll_add(&mut regs, x);
                }
                Self::hll_add(&mut regs, v);
                *self = Self::Hll(regs);
            }
            Self::Hll(regs) => Self::hll_add(regs, v),
        }
    }

    pub(crate) fn estimate(&self) -> u64 {
        match self {
            Self::Exact(map) => map.len() as u64,
            Self::Hll(regs) => {
                let mut sum_inv = 0.0f64;
                let mut zeros = 0usize;
                for &r in regs.iter() {
                    sum_inv += (-(r as f64)).exp2();
                    if r == 0 {
                        zeros += 1;
                    }
                }
                let m = HLL_M as f64;
                let raw = (HLL_ALPHA * m * m) / sum_inv;
                if raw <= 2.5 * m && zeros > 0 {
                    (m * (m / (zeros as f64)).ln()).round().max(1.0) as u64
                } else {
                    raw.round().max(1.0) as u64
                }
            }
        }
    }

    /// Issue `#213` (`RENA-STORE-I213-01`)：采样总体去重估算（Chao1 + Good-Turing / Coupon-Collector 反解）。
    pub(crate) fn estimate_population(&self, sample_n: u64, pop_total: u64, scale: f64) -> u64 {
        if pop_total == 0 {
            return 0;
        }
        if !scale.is_finite() || scale <= 1.0 + 1e-9 || sample_n == 0 {
            return self.estimate().min(pop_total);
        }
        match self {
            Self::Exact(map) => {
                let d_obs = map.len() as u64;
                if d_obs == 0 {
                    return 0;
                }
                let (mut f1, mut f2) = (0u64, 0u64);
                for &c in map.values() {
                    if c == 1 {
                        f1 += 1;
                    } else if c == 2 {
                        f2 += 1;
                    }
                }
                if f1 == 0 {
                    return d_obs.min(pop_total);
                }
                if f1 == d_obs {
                    return scale_count(d_obs, scale).min(pop_total);
                }
                let (f1f, f2f) = (f1 as f64, f2 as f64);
                let chao1_unseen = (f1f * (f1f - 1.0)) / (2.0 * (f2f + 1.0));
                let gt_cap = f1f * (scale - 1.0).max(0.0);
                let est = (d_obs as f64 + chao1_unseen.min(gt_cap)).round() as u64;
                let lo = d_obs.min(pop_total);
                est.clamp(lo, pop_total)
            }
            Self::Hll(_) => {
                let d_raw = self.estimate();
                if d_raw == 0 {
                    return 0;
                }
                let (d_s, n_s, pop_f) = (d_raw as f64, sample_n as f64, pop_total as f64);
                let hi = scale_count(d_raw, scale).min(pop_total) as f64;
                let lo_init = d_s.min(pop_f);
                if d_s >= 0.98 * n_s || hi <= lo_init + 0.5 {
                    return hi.round().max(1.0).min(pop_f) as u64;
                }
                let g = |d: f64| d * (-(-n_s / d).exp_m1());
                if g(hi) <= d_s {
                    return hi.round().min(pop_f) as u64;
                }
                let (mut lo, mut high) = (lo_init, hi);
                for _ in 0..32 {
                    let mid = 0.5 * (lo + high);
                    if g(mid) < d_s {
                        lo = mid;
                    } else {
                        high = mid;
                    }
                }
                (0.5 * (lo + high)).round().clamp(lo_init, pop_f) as u64
            }
        }
    }
}

#[inline]
pub(crate) fn scale_count(raw: u64, scale: f64) -> u64 {
    if raw == 0 || scale <= 1.0 + 1e-9 {
        raw
    } else {
        ((raw as f64) * scale).round().max(1.0) as u64
    }
}

pub(crate) struct RawStatsBuilder {
    pred_to_slot: HashMap<u32, usize>,
    slot_to_pred: Vec<u32>,
    last_p: Option<u32>,
    last_slot: usize,
    total: Vec<u64>,
    distinct_subj: Vec<u64>,
    distinct_obj: Vec<BoundedDistinctU64>,
    mcvs: Vec<RawSpaceSaving<u64>>,
    sketches: Vec<RawInlineSketch>,
    cur_s: Option<u64>,
    cur_s_mask: u64,
    cur_s_extra: Vec<usize>,
    pair_acc: HashMap<(usize, usize), u64>,
    obj_masks: HashMap<u64, u64>,
    obj_extra: HashMap<u64, Vec<u32>>,
    pub(crate) sampled_rows: usize,
}

impl RawStatsBuilder {
    pub(crate) fn new() -> Self {
        Self {
            pred_to_slot: HashMap::new(),
            slot_to_pred: Vec::new(),
            last_p: None,
            last_slot: 0,
            total: Vec::new(),
            distinct_subj: Vec::new(),
            distinct_obj: Vec::new(),
            mcvs: Vec::new(),
            sketches: Vec::new(),
            cur_s: None,
            cur_s_mask: 0,
            cur_s_extra: Vec::new(),
            pair_acc: HashMap::new(),
            obj_masks: HashMap::new(),
            obj_extra: HashMap::new(),
            sampled_rows: 0,
        }
    }

    #[inline]
    fn slot_for(&mut self, p: u32) -> usize {
        if self.last_p == Some(p) {
            return self.last_slot;
        }
        let slot = if let Some(&existing) = self.pred_to_slot.get(&p) {
            existing
        } else {
            let s = self.slot_to_pred.len();
            self.slot_to_pred.push(p);
            self.total.push(0);
            self.distinct_subj.push(0);
            self.distinct_obj.push(BoundedDistinctU64::new());
            self.mcvs.push(RawSpaceSaving::new());
            self.sketches.push(RawInlineSketch::new());
            self.pred_to_slot.insert(p, s);
            s
        };
        self.last_p = Some(p);
        self.last_slot = slot;
        slot
    }

    #[inline]
    fn record_pair_slots(pair_acc: &mut HashMap<(usize, usize), u64>, slots: &[usize]) {
        for (i, &a) in slots.iter().enumerate() {
            for &b in slots.iter().skip(i + 1) {
                let key = if a < b { (a, b) } else { (b, a) };
                *pair_acc.entry(key).or_insert(0) += 1;
            }
        }
    }

    #[inline]
    pub(crate) fn flush_subject(&mut self) {
        if self.cur_s.take().is_none() {
            return;
        }
        let mask = self.cur_s_mask;
        self.cur_s_mask = 0;
        let total_slots = (mask.count_ones() as usize) + self.cur_s_extra.len();
        if total_slots > 1 {
            let mut slot_buf = Vec::with_capacity(total_slots);
            let mut m = mask;
            while m != 0 {
                let b = m.trailing_zeros() as usize;
                m &= m - 1;
                slot_buf.push(b);
            }
            slot_buf.append(&mut self.cur_s_extra);
            Self::record_pair_slots(&mut self.pair_acc, &slot_buf);
        } else {
            self.cur_s_extra.clear();
        }
    }

    #[inline]
    pub(crate) fn ingest(&mut self, s: u64, p: u32, o: u64) {
        let slot = self.slot_for(p);
        self.sampled_rows += 1;
        self.total[slot] += 1;
        self.distinct_obj[slot].insert(o);
        self.mcvs[slot].observe(o);
        self.sketches[slot].observe(o);

        if self.cur_s != Some(s) {
            self.flush_subject();
            self.cur_s = Some(s);
        }
        if slot < 64 {
            let bit = 1u64 << slot;
            if (self.cur_s_mask & bit) == 0 {
                self.cur_s_mask |= bit;
                self.distinct_subj[slot] += 1;
            }
        } else if !self.cur_s_extra.contains(&slot) {
            self.cur_s_extra.push(slot);
            self.distinct_subj[slot] += 1;
        }

        if slot < 64 {
            let bit = 1u64 << slot;
            if let Some(m) = self.obj_masks.get_mut(&o) {
                *m |= bit;
            } else if self.obj_masks.len() < MAX_OBJ_MASK_TRACKED {
                self.obj_masks.insert(o, bit);
            }
        } else if let Some(v) = self.obj_extra.get_mut(&o) {
            if !v.contains(&p) {
                v.push(p);
            }
        } else if self.obj_extra.len() < MAX_OBJ_MASK_TRACKED {
            self.obj_extra.insert(o, vec![p]);
        }
    }

    #[inline]
    pub(crate) fn has_pred(&self, p: u32) -> bool {
        self.pred_to_slot.contains_key(&p)
    }

    pub(crate) fn finalize_scaled(
        self,
        scale: f64,
        decode_p: &dyn Fn(u32) -> Result<Option<NamedNode>, StorageError>,
        decode_o: &dyn Fn(u64) -> Result<Term, StorageError>,
    ) -> Result<GraphPredicateStats, StorageError> {
        let empty = HashMap::new();
        self.finalize_scaled_with_exact(scale, &empty, decode_p, decode_o)
    }

    pub(crate) fn finalize_scaled_with_exact(
        mut self,
        scale: f64,
        exact_totals: &HashMap<u32, u64>,
        decode_p: &dyn Fn(u32) -> Result<Option<NamedNode>, StorageError>,
        decode_o: &dyn Fn(u64) -> Result<Term, StorageError>,
    ) -> Result<GraphPredicateStats, StorageError> {
        self.flush_subject();
        let n = self.slot_to_pred.len();
        let mut p_names: Vec<Option<NamedNode>> = Vec::with_capacity(n);
        for &p in &self.slot_to_pred {
            p_names.push(decode_p(p)?);
        }

        let obj_masks = std::mem::take(&mut self.obj_masks);
        let mut obj_extra = std::mem::take(&mut self.obj_extra);
        let pred_to_slot = &self.pred_to_slot;
        let mut slot_buf: Vec<usize> = Vec::with_capacity(64);
        for (entity, mut m) in obj_masks {
            slot_buf.clear();
            while m != 0 {
                let b = m.trailing_zeros() as usize;
                m &= m - 1;
                slot_buf.push(b);
            }
            if let Some(ex) = obj_extra.remove(&entity) {
                for p in ex {
                    if let Some(&s) = pred_to_slot.get(&p) {
                        slot_buf.push(s);
                    }
                }
            }
            if slot_buf.len() > 1 {
                Self::record_pair_slots(&mut self.pair_acc, &slot_buf);
            }
        }
        for ex in obj_extra.into_values() {
            if ex.len() > 1 {
                slot_buf.clear();
                for p in ex {
                    if let Some(&s) = pred_to_slot.get(&p) {
                        slot_buf.push(s);
                    }
                }
                Self::record_pair_slots(&mut self.pair_acc, &slot_buf);
            }
        }

        let mut per_predicate = HashMap::with_capacity(n);
        let mut final_totals = Vec::with_capacity(n);
        let mut pred_scales = Vec::with_capacity(n);
        for (slot, p_name) in p_names.iter().enumerate().take(n) {
            let p_ord = self.slot_to_pred[slot];
            let (total, p_scale) = if let Some(&exact) = exact_totals.get(&p_ord) {
                let ps = ((exact as f64) / (self.total[slot].max(1) as f64)).max(1.0);
                (exact, ps)
            } else {
                (scale_count(self.total[slot], scale), scale)
            };
            final_totals.push(total);
            pred_scales.push(p_scale);
            if let Some(nn) = p_name {
                let ds = scale_count(self.distinct_subj[slot], p_scale).min(total);
                let do_cnt =
                    self.distinct_obj[slot].estimate_population(self.total[slot], total, p_scale);
                per_predicate.insert(
                    nn.clone(),
                    PredicateStat {
                        total,
                        distinct_subject: ds,
                        distinct_object: do_cnt,
                    },
                );
            }
        }

        let mut pair_count = HashMap::with_capacity(self.pair_acc.len() * 2);
        for ((a, b), raw_cnt) in self.pair_acc {
            let cnt = scale_count(raw_cnt, scale)
                .min(final_totals[a].min(final_totals[b]).saturating_mul(2));
            if cnt == 0 {
                continue;
            }
            if let (Some(na), Some(nb)) = (&p_names[a], &p_names[b]) {
                pair_count.insert((na.clone(), nb.clone()), cnt);
                pair_count.insert((nb.clone(), na.clone()), cnt);
            }
        }

        let mut object_sketches = HashMap::with_capacity(n);
        for (slot, (mcv_acc, sk_acc)) in self.mcvs.into_iter().zip(self.sketches).enumerate() {
            let Some(nn) = &p_names[slot] else { continue };
            let pred_total = final_totals[slot];
            let p_scale = pred_scales[slot];
            let raw_mcv = mcv_acc.into_sorted_entries(self.total[slot]);
            let mut mcv = Vec::with_capacity(raw_mcv.len());
            let mut rem = pred_total;
            for (oid, count, error) in raw_mcv {
                let c = scale_count(count, p_scale).min(rem);
                if c == 0 {
                    break;
                }
                rem = rem.saturating_sub(c);
                mcv.push(ObjectMcvEntry {
                    term: decode_o(oid)?,
                    count: c,
                    error: scale_count(error, p_scale).min(c),
                });
            }
            let mut inline_histograms = sk_acc.finalize();
            if p_scale > 1.0 + 1e-9 {
                for h in &mut inline_histograms {
                    h.count = scale_count(h.count, p_scale).min(pred_total);
                }
            }
            if !mcv.is_empty() || !inline_histograms.is_empty() {
                object_sketches.insert(
                    nn.clone(),
                    PredicateObjectSketch {
                        mcv,
                        inline_histograms,
                    },
                );
            }
        }

        Ok(GraphPredicateStats {
            per_predicate,
            pair_count,
            object_sketches,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_distinct_exact_and_hll_promotion() {
        let mut d = BoundedDistinctU64::new();
        for i in 0..EXACT_OBJ_CAP as u64 {
            d.insert(i * 17 + 3);
        }
        assert_eq!(d.estimate(), EXACT_OBJ_CAP as u64);
        for i in EXACT_OBJ_CAP as u64..100_000 {
            d.insert(i * 17 + 3);
        }
        assert!(matches!(d, BoundedDistinctU64::Hll(_)));
        let est = d.estimate();
        assert!(
            (90_000..=110_000).contains(&est),
            "HLL estimate {est} out of ±10% bound for 100k"
        );
    }

    #[test]
    fn estimate_population_exact_chao1_and_hll_boundaries() {
        let mut sat = BoundedDistinctU64::new();
        for i in 0..500u64 {
            sat.insert(i % 25);
        }
        assert_eq!(sat.estimate_population(500, 0, 42.0), 0);
        assert_eq!(sat.estimate_population(500, 100, f64::NAN), 25);
        assert_eq!(sat.estimate_population(500, 100, f64::INFINITY), 25);
        assert_eq!(sat.estimate_population(500, 100, 1.0), 25);
        assert_eq!(sat.estimate_population(0, 100, 42.0), 25);
        assert_eq!(sat.estimate_population(500, 20_528, 42.0), 25);

        let mut mixed = BoundedDistinctU64::new();
        for v in [1u64, 1, 1, 2, 2, 3, 4, 5, 6, 7] {
            mixed.insert(v);
        }
        assert_eq!(mixed.estimate_population(10, 5, 2.0), 5);

        let mut singletons = BoundedDistinctU64::new();
        for v in 0..100u64 {
            singletons.insert(v);
        }
        assert_eq!(singletons.estimate_population(100, 10_000, 42.0), 4_200);
        assert_eq!(singletons.estimate_population(100, 1_500, 42.0), 1_500);

        let mut one_s = BoundedDistinctU64::new();
        for v in [10u64, 10, 10, 20, 20, 30] {
            one_s.insert(v);
        }
        assert_eq!(one_s.estimate_population(6, 500, 40.0), 3);

        let mut many_s = BoundedDistinctU64::new();
        for v in 0..10u64 {
            many_s.insert(v);
            many_s.insert(v);
        }
        for v in 10..30u64 {
            many_s.insert(v);
        }
        assert_eq!(many_s.estimate_population(40, 10_000, 40.0), 47);
        assert_eq!(many_s.estimate_population(40, 10_000, 1.2), 34);

        let mut hll = BoundedDistinctU64::new();
        for i in 0..45_000u64 {
            hll.insert(splitmix64(i) % 30_000);
        }
        assert!(matches!(hll, BoundedDistinctU64::Hll(_)));
        let inv = hll.estimate_population(45_000, 1_000_000, 22.0);
        assert!(
            (24_000..=38_000).contains(&inv),
            "HLL inverse estimate {inv} out of range for 30k"
        );

        let mut hll_sat = BoundedDistinctU64::new();
        for i in 0..20_000u64 {
            hll_sat.insert(i);
        }
        let hi_est = hll_sat.estimate_population(20_000, 100_000, 3.0);
        assert!((50_000..=70_000).contains(&hi_est), "hi_est={hi_est}");
        assert_eq!(hll_sat.estimate_population(20_000, 5_000, 3.0), 5_000);

        let ds_raw = hll.estimate();
        assert_eq!(
            hll.estimate_population(45_000, ds_raw + 10, 1.5),
            ds_raw + 10
        );
    }
}
