//! Issue `#212` (`RENA-QUERY-I212-04`): `Slice -> Distinct -> Project -> OrderBy` 去重感知有界 Top-K。
//!
//! - 容量与淘汰严格由 `self.seen.len()` 驱动（严禁误用含过期死项的 `heap.len()`）；
//! - 任何 `peek()`/`pop()` 前先 `drain_stale_top()`，当 `heap.len() > need.saturating_mul(2).max(64)`
//!   时就地压缩重建堆并同步 `MemoryScopeGuard`；
//! - 遇 `@lang`/`0xF` 冲突时仅在纯 `order_keys`（不含 `seq`）严格更优时原位替换代表行。

use crate::algebra::{Expr, GraphName};
use crate::error::ExprError;
use crate::exec::guard::MemoryScopeGuard;
use crate::exec::physical::{expr_may_raise_static_error, PhysicalOp};
use crate::exec::slot::{
    slot_val_needs_canon_lookup, CanonLangKey, SlotEvalEnv, SlotRow, SLOT_UNBOUND,
};
use crate::exec::slot_expr::{cmp_slot_order_rows, eval_slot_order_key, SlotOrderKey};
use crate::exec::stream::{estimate_order_key_bytes_pub, RowStream};
use crate::optimize::rewrite::analysis::{expr_free_vars, expr_is_pure_deterministic};
use rena_rdf::term::Term;
use rena_storage::Graph;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

struct RepEntry {
    row: SlotRow,
    keys: Vec<SlotOrderKey>,
    key_bytes: u64,
    gen: u64,
    seq: u64,
}

struct DistinctHeapItem {
    key: Vec<CanonLangKey>,
    keys: Vec<SlotOrderKey>,
    gen: u64,
    seq: u64,
    dirs: Arc<[bool]>,
}

impl PartialEq for DistinctHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.gen == other.gen && self.seq == other.seq
    }
}

impl Eq for DistinctHeapItem {}

impl PartialOrd for DistinctHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DistinctHeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_slot_order_rows(&self.keys, &other.keys, &self.dirs)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

pub(crate) struct DistinctTopKStream<G: Graph> {
    input: RowStream<G>,
    conditions: Vec<(Expr, bool)>,
    proj_slots: Vec<usize>,
    drop_slots: Vec<usize>,
    start: usize,
    limit: usize,
    need: usize,
    seen: HashMap<Vec<CanonLangKey>, RepEntry>,
    heap: BinaryHeap<DistinctHeapItem>,
    results: Vec<SlotRow>,
    pos: usize,
    computed: bool,
    mem: MemoryScopeGuard,
    mem_bytes: u64,
    next_gen: u64,
    batch_cap: usize,
    decoded_buf: Vec<Vec<Option<Term>>>,
    decoded_pos: usize,
}

pub(crate) type DistinctTopKMatch<'a> = (
    &'a PhysicalOp,
    Vec<(Expr, bool)>,
    Vec<usize>,
    Vec<usize>,
    usize,
);

/// 尝试在 `open_slice_stream` 拦截 `Slice -> Distinct -> [Reduced]* -> Project -> [Reduced]* -> OrderBy`。
pub(crate) fn try_open_distinct_topk<'a, G: Graph>(
    input: &'a PhysicalOp,
    start: usize,
    limit: usize,
    heap_max: usize,
    env: &mut SlotEvalEnv<'_, G>,
) -> Option<DistinctTopKMatch<'a>> {
    if env.state.analyze.is_some() {
        return None;
    }
    let need = start.saturating_add(limit);
    if need == 0 || need > heap_max {
        return None;
    }
    let PhysicalOp::Distinct(d_in) = input else {
        return None;
    };
    let mut cursor = d_in.as_ref();
    while let PhysicalOp::Reduced(inner) = cursor {
        cursor = inner.as_ref();
    }
    let PhysicalOp::Project {
        input: p_in,
        projection,
    } = cursor
    else {
        return None;
    };
    if projection.is_empty() || projection.iter().any(|v| v.0 == "*") {
        return None;
    }
    let proj_set: HashSet<&str> = projection.iter().map(|v| v.0.as_str()).collect();
    let mut inner = p_in.as_ref();
    while let PhysicalOp::Reduced(r_in) = inner {
        inner = r_in;
    }
    let PhysicalOp::OrderBy {
        input: ob_in,
        conditions,
    } = inner
    else {
        return None;
    };
    if conditions.is_empty() {
        return None;
    }
    for (e, _) in conditions {
        if expr_may_raise_static_error(e) || !expr_is_pure_deterministic(e) {
            return None;
        }
        let fv = expr_free_vars(e);
        if fv.iter().any(|v| !proj_set.contains(v.as_str())) {
            return None;
        }
    }
    let mut keep_set: HashSet<usize> = HashSet::with_capacity(projection.len());
    let mut proj_slots: Vec<usize> = Vec::with_capacity(projection.len());
    for v in projection {
        if let Some(s) = env.state.var_layout.slot_of(&v.0) {
            if keep_set.insert(s) {
                proj_slots.push(s);
            }
        }
    }
    let drop_slots: Vec<usize> = (0..env.state.var_layout.total_len())
        .filter(|s| !keep_set.contains(s))
        .collect();
    Some((ob_in, conditions.clone(), proj_slots, drop_slots, need))
}

impl<G: Graph> DistinctTopKStream<G> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        input: RowStream<G>,
        conditions: Vec<(Expr, bool)>,
        proj_slots: Vec<usize>,
        drop_slots: Vec<usize>,
        start: usize,
        limit: usize,
        need: usize,
    ) -> Self {
        Self {
            input,
            conditions,
            proj_slots,
            drop_slots,
            start,
            limit,
            need,
            seen: HashMap::with_capacity(need.min(1024)),
            heap: BinaryHeap::with_capacity(need.min(1024)),
            results: Vec::new(),
            pos: 0,
            computed: false,
            mem: MemoryScopeGuard::new(),
            mem_bytes: 0,
            next_gen: 1,
            batch_cap: 512,
            decoded_buf: Vec::new(),
            decoded_pos: 0,
        }
    }

    pub(crate) fn take_child_streams(&mut self, out: &mut Vec<RowStream<G>>) {
        out.push(std::mem::replace(&mut self.input, RowStream::Exhausted));
    }

    pub(crate) fn set_batch_cap(&mut self, cap: usize) {
        self.batch_cap = cap.clamp(1, 512);
    }

    fn drain_stale_top(&mut self) {
        while let Some(top) = self.heap.peek() {
            let live = self.seen.get(&top.key).is_some_and(|e| e.gen == top.gen);
            if live {
                break;
            }
            self.heap.pop();
        }
    }

    fn entry_bytes(row_len: usize, key_len: usize, key_bytes: u64) -> u64 {
        (row_len as u64) * 8 + (key_len as u64) * 24 + key_bytes + 96
    }

    fn compact_heap_if_needed(&mut self, row_len: usize) -> Result<(), ExprError> {
        let threshold = self.need.saturating_mul(2).max(64);
        if self.heap.len() <= threshold {
            return Ok(());
        }
        let mut fresh = BinaryHeap::with_capacity(self.seen.len());
        for item in self.heap.drain() {
            if self.seen.get(&item.key).is_some_and(|e| e.gen == item.gen) {
                fresh.push(item);
            }
        }
        self.heap = fresh;
        if self.mem.has_lease() {
            let total: u64 = self
                .seen
                .values()
                .map(|e| Self::entry_bytes(row_len, self.proj_slots.len(), e.key_bytes))
                .sum();
            self.mem_bytes = total;
            self.mem.adjust_to(total)?;
        }
        Ok(())
    }

    fn eval_keys(
        conditions: &[(Expr, bool)],
        row: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<(Vec<SlotOrderKey>, u64), ExprError> {
        let mut keys = Vec::with_capacity(conditions.len());
        let mut kb = 0u64;
        for (expr, _) in conditions {
            let k = eval_slot_order_key(expr, row, &GraphName::Default, env)?;
            kb = kb.saturating_add(estimate_order_key_bytes_pub(&k));
            keys.push(k);
        }
        Ok((keys, kb))
    }

    fn ensure_computed(&mut self, env: &mut SlotEvalEnv<'_, G>) -> Result<(), ExprError> {
        if self.computed {
            return Ok(());
        }
        self.computed = true;
        let dirs: Arc<[bool]> = self
            .conditions
            .iter()
            .map(|(_, a)| *a)
            .collect::<Vec<_>>()
            .into();
        let row_len = env.state.var_layout.total_len();
        let track = self.mem.has_lease();
        let mut buf = SlotRow::new(row_len);
        let mut seq = 0u64;
        let key_len = self.proj_slots.len();

        while self.input.next_row(env, &mut buf)? {
            env.tick_checkpoint()?;
            for &s in &self.drop_slots {
                buf.set(s, SLOT_UNBOUND);
            }
            let mut key = Vec::with_capacity(key_len);
            let mut may_lang = false;
            for &s in &self.proj_slots {
                let v = buf.get(s);
                if slot_val_needs_canon_lookup(v) || v.top_nibble() == 0xF {
                    may_lang = true;
                }
                key.push(env.canon_key(v)?);
            }
            if self.seen.contains_key(&key) {
                if !may_lang {
                    continue;
                }
                let (new_keys, new_kb) = Self::eval_keys(&self.conditions, &buf, env)?;
                let existing = self.seen.get_mut(&key).expect("checked contains_key");
                if cmp_slot_order_rows(&new_keys, &existing.keys, &dirs)? == Ordering::Less {
                    let old_kb = existing.key_bytes;
                    let gen = self.next_gen;
                    self.next_gen += 1;
                    existing.row = buf.clone();
                    existing.keys = new_keys.clone();
                    existing.key_bytes = new_kb;
                    existing.gen = gen;
                    if track && new_kb > old_kb {
                        let d = new_kb - old_kb;
                        self.mem.charge(d)?;
                        self.mem_bytes = self.mem_bytes.saturating_add(d);
                    }
                    self.heap.push(DistinctHeapItem {
                        key,
                        keys: new_keys,
                        gen,
                        seq: existing.seq,
                        dirs: Arc::clone(&dirs),
                    });
                    self.compact_heap_if_needed(row_len)?;
                }
                continue;
            }

            let cur_seq = seq;
            seq += 1;
            let (new_keys, new_kb) = Self::eval_keys(&self.conditions, &buf, env)?;
            if self.seen.len() < self.need {
                let gen = self.next_gen;
                self.next_gen += 1;
                if track {
                    let delta = Self::entry_bytes(row_len, key_len, new_kb);
                    self.mem.charge(delta)?;
                    self.mem_bytes = self.mem_bytes.saturating_add(delta);
                }
                self.heap.push(DistinctHeapItem {
                    key: key.clone(),
                    keys: new_keys.clone(),
                    gen,
                    seq: cur_seq,
                    dirs: Arc::clone(&dirs),
                });
                self.seen.insert(
                    key,
                    RepEntry {
                        row: buf.clone(),
                        keys: new_keys,
                        key_bytes: new_kb,
                        gen,
                        seq: cur_seq,
                    },
                );
            } else {
                self.drain_stale_top();
                let replace = match self.heap.peek() {
                    Some(w) => cmp_slot_order_rows(&new_keys, &w.keys, &dirs)? == Ordering::Less,
                    None => false,
                };
                if replace {
                    let worst = self.heap.pop().expect("peeked Some");
                    let old_kb = self.seen.remove(&worst.key).map_or(0, |e| e.key_bytes);
                    let gen = self.next_gen;
                    self.next_gen += 1;
                    if track {
                        if new_kb > old_kb {
                            let d = new_kb - old_kb;
                            self.mem.charge(d)?;
                            self.mem_bytes = self.mem_bytes.saturating_add(d);
                        } else {
                            self.mem_bytes = self.mem_bytes.saturating_sub(old_kb - new_kb);
                        }
                    }
                    self.heap.push(DistinctHeapItem {
                        key: key.clone(),
                        keys: new_keys.clone(),
                        gen,
                        seq: cur_seq,
                        dirs: Arc::clone(&dirs),
                    });
                    self.seen.insert(
                        key,
                        RepEntry {
                            row: buf.clone(),
                            keys: new_keys,
                            key_bytes: new_kb,
                            gen,
                            seq: cur_seq,
                        },
                    );
                    self.compact_heap_if_needed(row_len)?;
                }
            }
        }

        self.input = RowStream::Exhausted;
        self.mem.flush_pending()?;
        let mut live: Vec<RepEntry> = self.seen.drain().map(|(_, e)| e).collect();
        self.heap.clear();
        live.sort_by(|a, b| {
            cmp_slot_order_rows(&a.keys, &b.keys, &dirs)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.seq.cmp(&b.seq))
        });
        self.results = live
            .into_iter()
            .skip(self.start)
            .take(self.limit)
            .map(|e| e.row)
            .collect();
        if track {
            let final_bytes = (self.results.len() as u64) * ((row_len as u64) * 8 + 16);
            self.mem_bytes = final_bytes;
            self.mem.adjust_to(final_bytes)?;
        }
        Ok(())
    }

    pub(crate) fn next_predecoded_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        out: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        self.ensure_computed(env)?;
        if self.decoded_pos < self.decoded_buf.len() {
            out.clear();
            out.extend(self.decoded_buf[self.decoded_pos].iter().cloned());
            self.decoded_pos += 1;
            return Ok(Some(true));
        }
        self.decoded_buf.clear();
        self.decoded_pos = 0;
        if self.pos >= self.results.len() {
            self.results.clear();
            self.mem.adjust_to(0)?;
            return Ok(Some(false));
        }
        let end = (self.pos + self.batch_cap.clamp(1, 512)).min(self.results.len());
        crate::exec::batch_decode::decode_slot_rows_batch(
            &self.results[self.pos..end],
            proj_slots,
            env,
            &mut self.decoded_buf,
        )?;
        self.pos = end;
        if self.decoded_buf.is_empty() {
            return Ok(Some(false));
        }
        out.clear();
        out.extend(self.decoded_buf[0].iter().cloned());
        self.decoded_pos = 1;
        Ok(Some(true))
    }

    pub(crate) fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        self.ensure_computed(env)?;
        if self.pos >= self.results.len() {
            self.results.clear();
            self.mem.adjust_to(0)?;
            return Ok(false);
        }
        out.copy_from_row(&self.results[self.pos]);
        self.pos += 1;
        Ok(true)
    }
}
