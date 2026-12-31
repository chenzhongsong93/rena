//! `#224` Stage 1 前缀 2-hit 过滤器 + 批量 Space-Saving 草图与开放寻址 `FastPrefixMap`。
//!
//! - 单例噪声（如 BSBM review 字面量含 `:`/`/`）仅写入固定大小 `seen_filter`（零堆分配丢弃）；
//! - 二次命中方才晋升 `counts`（初值 `2`），达 `2 * cap` 按节省字节批量剪枝至 `cap`（永不冻结）；
//! - `FastPrefixMap` 采用 FNV-1a 开放寻址，替代 `HashMap<String, u16>` 消除 `RandomState` SipHash。

use super::worker_cache::fnv1a_str;
use crate::node::str_prefix::{extract_candidate_prefix, MAX_PREFIXES, MIN_PREFIX_LEN};
use std::collections::HashMap;

pub(crate) const PFX_FILTER_SLOTS_TIGHT: usize = 4_096;
pub(crate) const PFX_FILTER_SLOTS_STD: usize = 16_384;
pub(crate) const PFX_SAMPLE_CAP_TIGHT: usize = 4_096;
pub(crate) const PFX_SAMPLE_CAP_STD: usize = 8_192;

pub(crate) struct PrefixSketch {
    seen_filter: Box<[u64]>,
    filter_mask: usize,
    counts: HashMap<Box<str>, u64>,
    cap: usize,
}

impl PrefixSketch {
    pub(crate) fn new(cap: usize, filter_slots: usize) -> Self {
        let cap = cap.max(64);
        let slots = filter_slots.next_power_of_two().max(1024);
        Self {
            seen_filter: vec![0u64; slots].into_boxed_slice(),
            filter_mask: slots - 1,
            counts: HashMap::new(),
            cap,
        }
    }

    #[inline]
    pub(crate) fn observe(&mut self, text: &str) {
        if text.len() <= MIN_PREFIX_LEN {
            return;
        }
        let Some(cand) = extract_candidate_prefix(text) else {
            return;
        };
        if let Some(cnt) = self.counts.get_mut(cand) {
            *cnt = cnt.saturating_add(1);
            return;
        }
        let h64 = fnv1a_str(cand).max(1);
        let slot = (h64 as usize) & self.filter_mask;
        if self.seen_filter[slot] != h64 {
            self.seen_filter[slot] = h64;
            return;
        }
        if self.counts.len() >= self.cap.saturating_mul(2) {
            self.prune_to_cap();
        }
        self.counts.insert(cand.into(), 2);
    }

    fn prune_to_cap(&mut self) {
        let mut ranked: Vec<(Box<str>, u64)> = self.counts.drain().collect();
        ranked.sort_unstable_by(|a, b| {
            let sa = a.1.saturating_mul((a.0.len().saturating_sub(2)) as u64);
            let sb = b.1.saturating_mul((b.0.len().saturating_sub(2)) as u64);
            sb.cmp(&sa).then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(self.cap);
        for (k, v) in ranked {
            self.counts.insert(k, v);
        }
    }

    pub(crate) fn merge_into(&mut self, global: &mut HashMap<String, u64>, global_cap: usize) {
        if self.counts.is_empty() {
            return;
        }
        for (k, v) in self.counts.drain() {
            if let Some(cnt) = global.get_mut(k.as_ref()) {
                *cnt = cnt.saturating_add(v);
            } else {
                global.insert(k.into_string(), v);
            }
        }
        if global.len() > global_cap {
            let keep = (global_cap / 2).max(MAX_PREFIXES);
            let mut ranked: Vec<(String, u64)> = global.drain().collect();
            ranked.sort_unstable_by(|a, b| {
                let sa = a.1.saturating_mul((a.0.len().saturating_sub(2)) as u64);
                let sb = b.1.saturating_mul((b.0.len().saturating_sub(2)) as u64);
                sb.cmp(&sa).then_with(|| a.0.cmp(&b.0))
            });
            ranked.truncate(keep);
            for (k, v) in ranked {
                global.insert(k, v);
            }
        }
    }
}

/// 面向 `<= 4096` 全局前缀的 FNV-1a 开放寻址只读查表结构（含首字节 256-bit 位图与长度界快退）。
pub(crate) struct FastPrefixMap {
    keys: Vec<Box<str>>,
    slots: Vec<u16>,
    mask: usize,
    first_byte_mask: [u64; 4],
    min_len: usize,
    max_len: usize,
}

impl FastPrefixMap {
    pub(crate) fn from_prefixes(prefixes: &[String]) -> Self {
        debug_assert!(prefixes.len() <= MAX_PREFIXES && MAX_PREFIXES < usize::from(u16::MAX));
        if prefixes.is_empty() {
            return Self {
                keys: Vec::new(),
                slots: Vec::new(),
                mask: 0,
                first_byte_mask: [0u64; 4],
                min_len: 0,
                max_len: 0,
            };
        }
        let cap = prefixes.len().saturating_mul(2).next_power_of_two().max(16);
        let mask = cap - 1;
        let mut slots = vec![u16::MAX; cap];
        let mut keys = Vec::with_capacity(prefixes.len());
        let mut first_byte_mask = [0u64; 4];
        let mut min_len = usize::MAX;
        let mut max_len = 0usize;
        for (idx, p) in prefixes.iter().enumerate() {
            if let Some(&fb) = p.as_bytes().first() {
                first_byte_mask[usize::from(fb >> 6)] |= 1u64 << (fb & 63);
            }
            min_len = min_len.min(p.len());
            max_len = max_len.max(p.len());
            keys.push(p.as_str().into());
            let mut pos = (fnv1a_str(p) as usize) & mask;
            while slots[pos] != u16::MAX {
                pos = (pos + 1) & mask;
            }
            slots[pos] = idx as u16;
        }
        Self {
            keys,
            slots,
            mask,
            first_byte_mask,
            min_len: if min_len == usize::MAX { 0 } else { min_len },
            max_len,
        }
    }

    #[inline]
    pub(crate) fn match_text(&self, text: &str) -> Option<(u16, usize)> {
        if self.slots.is_empty() || self.min_len == 0 {
            return None;
        }
        let b = text.as_bytes();
        if b.len() < self.min_len {
            return None;
        }
        let first = b[0];
        if (self.first_byte_mask[usize::from(first >> 6)] & (1u64 << (first & 63))) == 0 {
            return None;
        }
        let mut idx = b.len().min(self.max_len);
        while idx >= self.min_len {
            idx -= 1;
            let ch = b[idx];
            if (ch == b'/' || ch == b'#' || ch == b':' || ch == b'|')
                && text.is_char_boundary(idx + 1)
            {
                return self.get(&text[..idx + 1]).map(|pid| (pid, idx + 1));
            }
        }
        None
    }

    #[inline]
    pub(crate) fn get(&self, cand: &str) -> Option<u16> {
        if self.slots.is_empty() {
            return None;
        }
        let mut pos = (fnv1a_str(cand) as usize) & self.mask;
        loop {
            let pid = self.slots[pos];
            if pid == u16::MAX {
                return None;
            }
            if self.keys[usize::from(pid)].as_ref() == cand {
                return Some(pid);
            }
            pos = (pos + 1) & self.mask;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sketch_filters_singleton_noise_and_retains_hot_prefixes() {
        let mut sk = PrefixSketch::new(256, 16_384);
        // 注入 50,000 个互异含 ':' / '/' 的 BSBM 噪声单例
        for i in 0..50_000u32 {
            sk.observe(&format!("review-{i}: http://noise-{i}.example/item"));
        }
        assert!(
            sk.counts.len() < 64,
            "singletons should be filtered out, got {}",
            sk.counts.len()
        );
        // 再注入 200 个高频真实 IRI 前缀，全部必须进入并保留
        for p in 0..200u32 {
            let pfx = format!("http://bsbm.example/ns{p}/");
            for k in 0..10u32 {
                sk.observe(&format!("{pfx}item-{k}"));
            }
        }
        let mut global = HashMap::new();
        sk.merge_into(&mut global, 4_096);
        for p in 0..200u32 {
            let pfx = format!("http://bsbm.example/ns{p}/");
            let cnt = global.get(&pfx).copied().unwrap_or(0);
            assert_eq!(cnt, 10, "hot prefix {pfx} missing or miscounted");
        }
    }

    #[test]
    fn sketch_retains_small_dataset_two_hits_and_never_freezes_global() {
        let mut sk = PrefixSketch::new(64, 4_096);
        sk.observe("http://small.example/ns/a");
        sk.observe("http://small.example/ns/b");
        let mut global = HashMap::new();
        sk.merge_into(&mut global, 64);
        assert_eq!(global.get("http://small.example/ns/"), Some(&2));

        // 超过 global_cap 后仍通过剪枝接纳后续高频前缀
        for i in 0..200u32 {
            sk.observe(&format!("http://low{i}.example/p/x"));
            sk.observe(&format!("http://low{i}.example/p/y"));
        }
        sk.merge_into(&mut global, 64);
        assert!(global.len() <= 64.max(MAX_PREFIXES));
        for k in 0..50u32 {
            sk.observe(&format!("http://late-hot.example/ns/item{k}"));
        }
        sk.merge_into(&mut global, 64);
        assert!(
            global
                .get("http://late-hot.example/ns/")
                .copied()
                .unwrap_or(0)
                >= 50
        );
    }

    #[test]
    fn fast_prefix_map_matches_0_to_4096_entries() {
        let empty = FastPrefixMap::from_prefixes(&[]);
        assert_eq!(empty.get("http://ex.org/"), None);

        let pfxs: Vec<String> = (0..MAX_PREFIXES)
            .map(|i| format!("http://ex.org/ns{i:04}/"))
            .collect();
        let map = FastPrefixMap::from_prefixes(&pfxs);
        for (i, p) in pfxs.iter().enumerate() {
            assert_eq!(map.get(p), Some(i as u16));
        }
        assert_eq!(map.get("http://ex.org/missing/"), None);
        assert_eq!(empty.match_text("http://ex.org/item"), None);
        let small = FastPrefixMap::from_prefixes(&["http://ex.org/ns/".to_string()]);
        assert_eq!(small.match_text("urn:other:foo"), None);
        assert_eq!(small.match_text("http:/"), None);
        assert_eq!(
            small.match_text("http://ex.org/ns/review:tail:noise"),
            Some((0, "http://ex.org/ns/".len()))
        );
        assert_eq!(small.match_text("https://ex.org/ns/item"), None);
        // 异长父子前缀、len == min_len 空后缀与分隔符后多字节 UTF-8 边界
        let multi = FastPrefixMap::from_prefixes(&[
            "http://ex.org/a/".to_string(),
            "http://ex.org/a/b/".to_string(),
        ]);
        assert_eq!(multi.match_text("http://ex.org/a/"), Some((0, 16)));
        assert_eq!(multi.match_text("http://ex.org/a/b/中文"), Some((1, 18)));
        assert_eq!(multi.match_text("http://ex.org/a/中文"), Some((0, 16)));
    }
}
