//! `#155` SwissTable 平铺 `FlatHashJoin` + `MorselPool` 有界并行探测（父单源建 `Arc<FlatJoinCore>` 并记录 `has_lang_keys`/`has_ephemeral_keys`，
//! 仅当二者均为 `false` 时 Worker 只读探测；右批命中 `val.is_ephemeral() || slot_val_needs_canon_lookup(val)` 时 Worker 绝不解码比对，仅收集入
//! `fallback_indices` 交父 `&mut SlotEvalEnv` (`slots_compatible`) 完成单源匹配，严禁向 Worker 传 `CanonKeyArena::CanonId(u32)`/`0xF`/`&G`/`&mut SlotEnvState`）。

use crate::error::ExprError;
use crate::exec::guard::MemoryScopeGuard;
use crate::exec::morsel::{self, worker_checkpoint, MorselPool};
use crate::exec::simd_ops::{hash_u64_batch, match_h2_group};
use crate::exec::slot::{slot_val_needs_canon_lookup, CanonLangKey, SlotEvalEnv, SlotRow, SlotVal};
use crate::exec::vec_batch::{ColumnBatch, BATCH_CAP};
use rena_storage::Graph;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const CTRL_EMPTY: u8 = 0xFF;
const GROUP_SIZE: usize = 16;
const PARALLEL_RIGHT_BATCH_THRESHOLD: usize = 2;

#[inline]
fn mix_hash_scalar(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn hash_key_slice(keys: &[u64]) -> u64 {
    if keys.len() == 1 {
        return mix_hash_scalar(keys[0]);
    }
    let mut h = 0x517C_C1B7_2722_0A95u64;
    for &k in keys {
        h = (h ^ mix_hash_scalar(k))
            .rotate_left(19)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    h
}

#[inline]
fn h2_tag(hash: u64) -> u8 {
    ((hash >> 57) as u8) & 0x7F
}

#[derive(Clone, Copy)]
struct FlatSlot {
    hash: u64,
    key_off: u32,
    head_row: u32,
}

/// 不可变可并发共享的连接索引核（当 `!has_lang_keys && !has_ephemeral_keys` 时全 `Direct(u64)` 探测）。
pub(crate) struct FlatJoinCore {
    pub(crate) rows: Vec<SlotRow>,
    pub(crate) partial_indices: Vec<usize>,
    pub(crate) common_slots: Vec<usize>,
    pub(crate) has_lang_keys: bool,
    pub(crate) has_ephemeral_keys: bool,
    key_len: usize,
    flat_keys: Vec<u64>,
    next_row: Vec<u32>,
    ctrls: Vec<[u8; GROUP_SIZE]>,
    slots: Vec<Option<FlatSlot>>,
    num_buckets: usize,
    lang_buckets: HashMap<Vec<CanonLangKey>, Vec<usize>>,
}

impl FlatJoinCore {
    fn new_empty(common_slots: Vec<usize>) -> Self {
        let key_len = common_slots.len();
        Self {
            rows: Vec::new(),
            partial_indices: Vec::new(),
            common_slots,
            has_lang_keys: false,
            has_ephemeral_keys: false,
            key_len,
            flat_keys: Vec::new(),
            next_row: Vec::new(),
            ctrls: Vec::new(),
            slots: Vec::new(),
            num_buckets: 0,
            lang_buckets: HashMap::new(),
        }
    }

    fn init_swiss(&mut self, cap_buckets: usize) {
        let cap = cap_buckets.max(GROUP_SIZE).next_power_of_two();
        let groups = cap / GROUP_SIZE;
        self.ctrls = vec![[CTRL_EMPTY; GROUP_SIZE]; groups];
        self.slots = vec![None; cap];
        self.num_buckets = cap;
    }

    fn resize_swiss(&mut self) {
        let new_cap = (self.num_buckets * 2).max(GROUP_SIZE * 2);
        let new_groups = new_cap / GROUP_SIZE;
        let group_mask = new_groups - 1;
        let mut new_ctrls = vec![[CTRL_EMPTY; GROUP_SIZE]; new_groups];
        let mut new_slots = vec![None; new_cap];
        for old_slot in self.slots.iter().flatten() {
            let mut g = ((old_slot.hash as usize) >> 4) & group_mask;
            loop {
                let empties = match_h2_group(&new_ctrls[g], CTRL_EMPTY);
                if empties != 0 {
                    let tz = empties.trailing_zeros() as usize;
                    let idx = (g << 4) + tz;
                    new_ctrls[g][tz] = h2_tag(old_slot.hash);
                    new_slots[idx] = Some(*old_slot);
                    break;
                }
                g = (g + 1) & group_mask;
            }
        }
        self.ctrls = new_ctrls;
        self.slots = new_slots;
        self.num_buckets = new_cap;
    }

    fn insert_swiss_row(&mut self, row_idx: usize, key: &[u64], hash: u64) {
        if self.num_buckets == 0 {
            self.init_swiss(32);
        }
        if (self.flat_keys.len() / self.key_len.max(1)) * 4 >= self.num_buckets * 3 {
            self.resize_swiss();
        }
        let tag = h2_tag(hash);
        let group_mask = self.ctrls.len() - 1;
        let mut g = ((hash as usize) >> 4) & group_mask;
        loop {
            let mut matches = match_h2_group(&self.ctrls[g], tag);
            while matches != 0 {
                let tz = matches.trailing_zeros() as usize;
                let idx = (g << 4) + tz;
                if let Some(ref mut sl) = self.slots[idx] {
                    if sl.hash == hash {
                        let off = sl.key_off as usize;
                        if &self.flat_keys[off..off + self.key_len] == key {
                            self.next_row[row_idx] = sl.head_row;
                            sl.head_row = row_idx as u32;
                            return;
                        }
                    }
                }
                matches &= matches - 1;
            }
            let empties = match_h2_group(&self.ctrls[g], CTRL_EMPTY);
            if empties != 0 {
                let tz = empties.trailing_zeros() as usize;
                let idx = (g << 4) + tz;
                let key_off = self.flat_keys.len() as u32;
                self.flat_keys.extend_from_slice(key);
                self.ctrls[g][tz] = tag;
                self.next_row[row_idx] = u32::MAX;
                self.slots[idx] = Some(FlatSlot {
                    hash,
                    key_off,
                    head_row: row_idx as u32,
                });
                return;
            }
            g = (g + 1) & group_mask;
        }
    }

    fn migrate_prefix_to_lang_buckets<G: Graph>(
        &mut self,
        prefix_len: usize,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<(), ExprError> {
        self.ctrls.clear();
        self.slots.clear();
        self.flat_keys.clear();
        self.next_row.clear();
        if prefix_len == 0 {
            return Ok(());
        }
        let partial_set: std::collections::HashSet<usize> =
            self.partial_indices.iter().copied().collect();
        for (idx, row) in self.rows[..prefix_len].iter().enumerate() {
            if partial_set.contains(&idx) {
                continue;
            }
            let mut key = Vec::with_capacity(self.common_slots.len());
            for &s in &self.common_slots {
                key.push(env.canon_key(row.get(s))?);
            }
            self.lang_buckets.entry(key).or_default().push(idx);
        }
        Ok(())
    }

    /// Worker 只读探测单个规范 `u64` 键（不含 `partial_indices`），将命中左行下标（逆插入序）追入 `out`。
    fn probe_swiss_bucket_exact(&self, key: &[u64], hash: u64, out: &mut Vec<usize>) {
        if self.num_buckets == 0 {
            return;
        }
        let tag = h2_tag(hash);
        let group_mask = self.ctrls.len() - 1;
        let mut g = ((hash as usize) >> 4) & group_mask;
        loop {
            let mut matches = match_h2_group(&self.ctrls[g], tag);
            while matches != 0 {
                let tz = matches.trailing_zeros() as usize;
                let idx = (g << 4) + tz;
                if let Some(ref sl) = self.slots[idx] {
                    if sl.hash == hash {
                        let off = sl.key_off as usize;
                        if &self.flat_keys[off..off + self.key_len] == key {
                            let mut cur = sl.head_row;
                            while cur != u32::MAX {
                                out.push(cur as usize);
                                cur = self.next_row[cur as usize];
                            }
                            return;
                        }
                    }
                }
                matches &= matches - 1;
            }
            if match_h2_group(&self.ctrls[g], CTRL_EMPTY) != 0 {
                return;
            }
            g = (g + 1) & group_mask;
        }
    }

    fn push_compatible_indices(
        &self,
        key_buf: &[u64],
        phys: usize,
        indices: &[usize],
        matched: &mut Vec<(usize, usize)>,
    ) -> bool {
        for &l_idx in indices {
            let lrow = &self.rows[l_idx];
            let mut ok = true;
            for (ki, &slot) in self.common_slots.iter().enumerate() {
                let rv = key_buf[ki];
                if rv == 0 {
                    continue;
                }
                let lv = lrow.get(slot);
                if lv.is_unbound() {
                    continue;
                }
                if lv.is_ephemeral() || slot_val_needs_canon_lookup(lv) {
                    return false;
                }
                if lv.0 != rv {
                    ok = false;
                    break;
                }
            }
            if ok {
                matched.push((l_idx, phys));
            }
        }
        true
    }

    /// Worker 只读整批探测：遇到 `0xF` 或 `slot_val_needs_canon_lookup` 时绝不比较，
    /// 直接归入 `fallback_phys` 交父 `&mut SlotEvalEnv` 单源精确完成。
    pub(crate) fn probe_batch_read_only(
        &self,
        batch: &ColumnBatch,
        abort: &AtomicBool,
        matched_pairs: &mut Vec<(usize, usize)>,
        fallback_phys: &mut Vec<usize>,
    ) -> Result<(), ExprError> {
        matched_pairs.clear();
        fallback_phys.clear();
        if self.rows.is_empty() || batch.is_empty() {
            return Ok(());
        }
        if self.common_slots.is_empty() {
            for pos in 0..batch.sel.len {
                let phys = batch.sel.get(pos) as usize;
                for l_idx in 0..self.rows.len() {
                    if (matched_pairs.len() & 1023) == 0 {
                        worker_checkpoint(abort)?;
                    }
                    matched_pairs.push((l_idx, phys));
                }
            }
            return Ok(());
        }
        let mut hashes = [0u64; BATCH_CAP];
        let is_single = self.common_slots.len() == 1;
        if is_single {
            hash_u64_batch(
                batch.cols[self.common_slots[0]].as_slice(batch.len),
                batch.len,
                &mut hashes,
            );
        }
        let (mut cands, mut key_buf) =
            (Vec::with_capacity(16), vec![0u64; self.common_slots.len()]);
        for pos in 0..batch.sel.len {
            let phys = batch.sel.get(pos) as usize;
            let (mut all_bound, mut need_parent) = (true, false);
            for (ki, &slot) in self.common_slots.iter().enumerate() {
                let raw = batch.get_raw(slot, phys);
                let sv = SlotVal(raw);
                if sv.is_unbound() {
                    all_bound = false;
                } else if sv.is_ephemeral() || slot_val_needs_canon_lookup(sv) {
                    need_parent = true;
                }
                key_buf[ki] = raw;
            }
            if need_parent {
                fallback_phys.push(phys);
                continue;
            }
            if !all_bound {
                let prev_len = matched_pairs.len();
                let mut fb = false;
                for l_idx in 0..self.rows.len() {
                    if (matched_pairs.len() & 1023) == 0 {
                        worker_checkpoint(abort)?;
                    }
                    let lrow = &self.rows[l_idx];
                    let mut ok = true;
                    for (ki, &slot) in self.common_slots.iter().enumerate() {
                        let rv = key_buf[ki];
                        if rv == 0 {
                            continue;
                        }
                        let lv = lrow.get(slot);
                        if lv.is_unbound() {
                            continue;
                        }
                        if lv.is_ephemeral() || slot_val_needs_canon_lookup(lv) {
                            matched_pairs.truncate(prev_len);
                            fallback_phys.push(phys);
                            fb = true;
                            break;
                        }
                        if lv.0 != rv {
                            ok = false;
                            break;
                        }
                    }
                    if fb {
                        break;
                    }
                    if ok {
                        matched_pairs.push((l_idx, phys));
                    }
                }
                continue;
            }
            cands.clear();
            let h = if is_single {
                hashes[phys]
            } else {
                hash_key_slice(&key_buf)
            };
            self.probe_swiss_bucket_exact(&key_buf, h, &mut cands);
            let prev_len = matched_pairs.len();
            for &l_idx in cands.iter().rev() {
                if (matched_pairs.len() & 1023) == 0 {
                    worker_checkpoint(abort)?;
                }
                matched_pairs.push((l_idx, phys));
            }
            if !self.partial_indices.is_empty()
                && !self.push_compatible_indices(
                    &key_buf,
                    phys,
                    &self.partial_indices,
                    matched_pairs,
                )
            {
                matched_pairs.truncate(prev_len);
                fallback_phys.push(phys);
            }
        }
        Ok(())
    }
}

pub(crate) struct FlatJoinTable {
    pub(crate) core: Arc<FlatJoinCore>,
    pub(crate) mem: MemoryScopeGuard,
}

impl FlatJoinTable {
    pub(crate) fn empty(common_slots: Vec<usize>) -> Self {
        Self {
            core: Arc::new(FlatJoinCore::new_empty(common_slots)),
            mem: MemoryScopeGuard::new(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.core.rows.is_empty()
    }

    #[inline]
    pub(crate) fn can_parallel_probe(&self) -> bool {
        !self.core.common_slots.is_empty()
            && !self.core.has_lang_keys
            && !self.core.has_ephemeral_keys
            && !self.core.rows.is_empty()
    }

    pub(crate) fn insert_row<G: Graph>(
        &mut self,
        row: &SlotRow,
        row_len: usize,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<(), ExprError> {
        let track = self.mem.has_lease();
        if track {
            self.mem.charge(crate::exec::slot::flat_join_row_bytes(
                row_len,
                self.core.common_slots.len(),
            ))?;
        }
        let core = Arc::get_mut(&mut self.core)
            .ok_or_else(|| ExprError::Value("FlatJoinTable aliased during build".into()))?;
        let idx = core.rows.len();
        core.rows.push(row.clone());

        let prev_lang = core.has_lang_keys || core.has_ephemeral_keys;
        let mut all_bound = true;
        let mut raw_key = Vec::with_capacity(core.common_slots.len());
        for &slot in &core.common_slots {
            let v = row.get(slot);
            if v.is_unbound() {
                all_bound = false;
            } else if v.is_ephemeral() {
                core.has_ephemeral_keys = true;
            } else if slot_val_needs_canon_lookup(v) {
                let ck = env.canon_key(v)?;
                if matches!(ck, CanonLangKey::CanonId(_)) {
                    core.has_lang_keys = true;
                }
            }
            raw_key.push(v.0);
        }
        let now_lang = core.has_lang_keys || core.has_ephemeral_keys;
        if !prev_lang && now_lang {
            core.migrate_prefix_to_lang_buckets(idx, env)?;
        }
        if !all_bound {
            core.partial_indices.push(idx);
            if !now_lang {
                core.next_row.push(u32::MAX);
            }
            return Ok(());
        }
        if now_lang {
            let mut key = Vec::with_capacity(core.common_slots.len());
            for &slot in &core.common_slots {
                key.push(env.canon_key(row.get(slot))?);
            }
            core.lang_buckets.entry(key).or_default().push(idx);
        } else {
            core.next_row.push(u32::MAX);
            let h = hash_key_slice(&raw_key);
            core.insert_swiss_row(idx, &raw_key, h);
        }
        Ok(())
    }

    pub(crate) fn collect_candidates<G: Graph>(
        &self,
        probe: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
        out_indices: &mut Vec<usize>,
    ) -> Result<(), ExprError> {
        out_indices.clear();
        let core = &self.core;
        if core.rows.is_empty() {
            return Ok(());
        }
        if core.common_slots.is_empty() {
            out_indices.extend(0..core.rows.len());
            return Ok(());
        }
        if core.has_lang_keys || core.has_ephemeral_keys {
            let mut key = Vec::with_capacity(core.common_slots.len());
            let mut all_bound = true;
            for &slot in &core.common_slots {
                let v = probe.get(slot);
                if v.is_unbound() {
                    all_bound = false;
                    break;
                }
                key.push(env.canon_key(v)?);
            }
            if all_bound {
                if let Some(b) = core.lang_buckets.get(&key) {
                    out_indices.extend_from_slice(b);
                }
                out_indices.extend_from_slice(&core.partial_indices);
            } else {
                out_indices.extend(0..core.rows.len());
            }
            return Ok(());
        }
        let mut raw_key = Vec::with_capacity(core.common_slots.len());
        let mut all_bound = true;
        for &slot in &core.common_slots {
            let v = probe.get(slot);
            if v.is_unbound() {
                all_bound = false;
                break;
            }
            if v.is_ephemeral() || slot_val_needs_canon_lookup(v) {
                // 运行期右端碰到 0xF 或 @lang 需检查全表（极少见或降级单源比对）
                out_indices.extend(0..core.rows.len());
                return Ok(());
            }
            raw_key.push(v.0);
        }
        if !all_bound {
            out_indices.extend(0..core.rows.len());
        } else {
            let h = hash_key_slice(&raw_key);
            let mut rev = Vec::new();
            core.probe_swiss_bucket_exact(&raw_key, h, &mut rev);
            out_indices.extend(rev.into_iter().rev());
            out_indices.extend_from_slice(&core.partial_indices);
        }
        Ok(())
    }

    pub(crate) fn clear_and_release(&mut self) -> Result<(), ExprError> {
        self.core = Arc::new(FlatJoinCore::new_empty(self.core.common_slots.clone()));
        self.mem.adjust_to(0)?;
        Ok(())
    }
}

pub(crate) struct WaveProbeBatch {
    pub(crate) right_batch: ColumnBatch,
    pub(crate) matched_pairs: Vec<(usize, usize)>,
    pub(crate) fallback_phys: Vec<usize>,
}

/// 若右批数量达标且表纯净（无 `@lang`/`0xF`），通过 `MorselPool` 并行探测整个波次！
pub(crate) fn parallel_probe_batches(
    core: &Arc<FlatJoinCore>,
    batches: Vec<ColumnBatch>,
) -> Result<Vec<WaveProbeBatch>, ExprError> {
    let n = batches.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let workers = if n < PARALLEL_RIGHT_BATCH_THRESHOLD || !morsel::vectorized_enabled() {
        1
    } else {
        morsel::configured_parallel_workers()
    };
    type WaveProbeSlots = Arc<Vec<std::sync::Mutex<Option<(Vec<(usize, usize)>, Vec<usize>)>>>>;
    let in_arcs: Vec<Arc<ColumnBatch>> = batches.into_iter().map(Arc::new).collect();
    let results: WaveProbeSlots = Arc::new((0..n).map(|_| std::sync::Mutex::new(None)).collect());
    let core_w = Arc::clone(core);
    let in_arcs_arc = Arc::new(in_arcs);
    let in_w = Arc::clone(&in_arcs_arc);
    let res_w = Arc::clone(&results);

    MorselPool::global().run_wave(n, workers, move |idx, abort| {
        worker_checkpoint(abort)?;
        let mut pairs = Vec::new();
        let mut fb = Vec::new();
        core_w.probe_batch_read_only(&in_w[idx], abort, &mut pairs, &mut fb)?;
        *res_w[idx]
            .lock()
            .map_err(|_| ExprError::Value("join probe lock poisoned".into()))? = Some((pairs, fb));
        Ok(())
    })?;

    let batches_back = Arc::try_unwrap(in_arcs_arc)
        .unwrap_or_else(|a| (*a).clone())
        .into_iter()
        .map(|arc| Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone()))
        .collect::<Vec<_>>();
    let mut out = Vec::with_capacity(n);
    for (i, right_batch) in batches_back.into_iter().enumerate() {
        let (matched_pairs, fallback_phys) = results[i]
            .lock()
            .map_err(|_| ExprError::Value("join result lock poisoned".into()))?
            .take()
            .unwrap_or_default();
        out.push(WaveProbeBatch {
            right_batch,
            matched_pairs,
            fallback_phys,
        });
    }
    Ok(out)
}
