//! `#155` `VecSort`：批级 `!val.is_ephemeral()` 守卫 + Worker 并行提键/分块稳排 + `k`-路 `BinaryHeap` 归并
//!
//! 关键安全契约：
//! 1. 仅在非 Top-K、`rows.len() >= 8192` 且所有排序表达纯变量时触发并行路径；
//! 2. 批级 `!val.is_ephemeral()` 扫查活跃排序列：
//!    - 无 `0xF` 且具备 `NativeReadHandle`：Workers 直接持 `&dyn NativeReadHandle` 并行提键为 owned `SlotOrderKey`；
//!    - 遇上游 `BIND`/`VALUES` 产生任意 `0xF`：改由父线程带 `&mut SlotEvalEnv` 顺序提取 owned `SlotOrderKey`（绝不向 Worker 解码 `0xF` 报伪 `DictMiss`）；
//! 3. 已提键之 `SlotOrderKey` 为纯拥有型 `Send + Sync`（零 `0xF` 引用），安全交由 Workers 对不相交切片并行 `sort_unstable_by`（含 `seq` tie-breaker）+ 父线程 `k`-路归并。

use crate::algebra::{Expr, GraphName};
use crate::error::ExprError;
use crate::exec::guard::{self, estimate_term_bytes, MemoryScopeGuard};
use crate::exec::morsel::{self, worker_checkpoint, MorselPool};
use crate::exec::slot::{SlotEvalEnv, SlotRow, SlotVal};
use crate::exec::slot_expr::{cmp_slot_order_rows, eval_slot_order_key, SlotOrderKey};
use rena_rdf::term::Term;
use rena_storage::{Graph, NativeReadHandle};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

const PARALLEL_SORT_THRESHOLD: usize = 8192;

#[derive(Clone)]
pub(crate) struct KeyedSortRow {
    pub(crate) row: SlotRow,
    pub(crate) keys: Vec<SlotOrderKey>,
    pub(crate) seq: u64,
}

#[inline]
pub(crate) fn estimate_order_key_bytes_pub(k: &SlotOrderKey) -> u64 {
    match k {
        SlotOrderKey::Unbound | SlotOrderKey::Inline(_) => 8,
        SlotOrderKey::Decoded(t) => estimate_term_bytes(t) + 16,
    }
}

fn any_ephemeral_sort_key(rows: &[SlotRow], slots: &[Option<usize>]) -> bool {
    for r in rows {
        for s_opt in slots {
            if let Some(s) = *s_opt {
                if r.get(s).is_ephemeral() {
                    return true;
                }
            }
        }
    }
    false
}

#[inline]
fn extract_key_with_handle(
    val: SlotVal,
    handle: &dyn NativeReadHandle,
    l1: &mut HashMap<u64, Term>,
) -> Result<SlotOrderKey, ExprError> {
    if val.is_unbound() {
        return Ok(SlotOrderKey::Unbound);
    }
    if val.is_inline() {
        return Ok(SlotOrderKey::Inline(val));
    }
    if let Some(t) = l1.get(&val.0) {
        return Ok(SlotOrderKey::Decoded(t.clone()));
    }
    let t = handle
        .decode_term_id(val.0)
        .map_err(ExprError::from_storage)?
        .ok_or_else(|| ExprError::Storage(format!("missing dictionary TermId {:#x}", val.0)))?;
    if l1.len() < 4096 {
        l1.insert(val.0, t.clone());
    }
    Ok(SlotOrderKey::Decoded(t))
}

struct MergeItem {
    chunk_idx: usize,
    pos: usize,
    dirs: Arc<[bool]>,
    row_ref_keys: Vec<SlotOrderKey>,
    seq: u64,
}

impl PartialEq for MergeItem {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
    }
}
impl Eq for MergeItem {}
impl PartialOrd for MergeItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MergeItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap 为大顶堆；逆转比较使得堆顶弹出字典/数值序最小者
        cmp_slot_order_rows(&other.row_ref_keys, &self.row_ref_keys, &self.dirs)
            .unwrap_or(Ordering::Equal)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// 若条件全部为纯变量，执行批级 `0xF` 守卫分派的并行 `VecSort`，返回倒序结果 `sorted`（供 `.pop()` 输出）。
pub(crate) fn sort_rows_vec<G: Graph>(
    raw_rows: Vec<SlotRow>,
    conditions: &[(Expr, bool)],
    env: &mut SlotEvalEnv<'_, G>,
    mem: &mut MemoryScopeGuard,
) -> Result<Vec<SlotRow>, ExprError> {
    let n = raw_rows.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let row_len = env.state.var_layout.total_len();
    let dirs: Arc<[bool]> = conditions
        .iter()
        .map(|(_, a)| *a)
        .collect::<Vec<_>>()
        .into();
    let all_pure_vars = conditions
        .iter()
        .all(|(e, _)| matches!(e, Expr::Variable(_)));
    let handle = env.graph.parallel_read_handle();
    let can_parallel = n >= PARALLEL_SORT_THRESHOLD
        && morsel::vectorized_enabled()
        && env.state.analyze.is_none()
        && all_pure_vars;

    if !can_parallel {
        return sort_serial_fallback(raw_rows, conditions, &dirs, row_len, env, mem);
    }

    let sort_slots: Vec<Option<usize>> = conditions
        .iter()
        .map(|(e, _)| match e {
            Expr::Variable(v) => env.state.var_layout.slot_of(&v.0),
            _ => None,
        })
        .collect();
    let has_ephem = any_ephemeral_sort_key(&raw_rows, &sort_slots);
    let workers = morsel::configured_parallel_workers();
    let num_chunks = workers.clamp(2, 8);
    let chunk_size = n.div_ceil(num_chunks);
    let track = mem.has_lease();
    let lease = guard::current_memory_lease();
    struct SortChargeGuard {
        lease: Option<Arc<crate::exec::guard::QueryMemoryLease>>,
        charged: Arc<AtomicU64>,
    }
    impl Drop for SortChargeGuard {
        fn drop(&mut self) {
            let b = self.charged.swap(0, AtomicOrdering::SeqCst);
            if let (Some(ref l), true) = (&self.lease, b > 0) {
                l.release_bytes(b);
            }
        }
    }
    let worker_charge_guard = SortChargeGuard {
        lease: lease.clone(),
        charged: Arc::new(AtomicU64::new(0)),
    };

    let h_opt = if !has_ephem { handle.as_ref() } else { None };
    let mut sorted_chunks: Vec<Vec<KeyedSortRow>> = if let Some(h_ref) = h_opt {
        let h_arc = Arc::clone(h_ref);
        let rows_arc = Arc::new(raw_rows);
        let slots_arc = Arc::new(sort_slots);
        let dirs_w = Arc::clone(&dirs);
        let out_chunks: Arc<Vec<Mutex<Vec<KeyedSortRow>>>> =
            Arc::new((0..num_chunks).map(|_| Mutex::new(Vec::new())).collect());
        let out_w = Arc::clone(&out_chunks);
        let charged_w = Arc::clone(&worker_charge_guard.charged);
        let lease_w = lease.clone();

        MorselPool::global().run_wave(num_chunks, workers, move |ci, abort| {
            let start = ci * chunk_size;
            let end = (start + chunk_size).min(n);
            if start >= end {
                return Ok(());
            }
            let (mut l1, mut local) = (HashMap::new(), Vec::with_capacity(end - start));
            let mut batch_bytes = 0u64;
            let mut seq_base = start as u64;
            for wave_slice in rows_arc[start..end].chunks(1024) {
                if l1.len() > 8192 {
                    l1.clear();
                }
                let mut missing_ids: Vec<u64> = Vec::new();
                for row in wave_slice {
                    for &s_opt in slots_arc.iter() {
                        if let Some(s) = s_opt {
                            let raw = row.get(s).0;
                            if raw != 0
                                && !crate::exec::slot::SlotVal(raw).is_inline()
                                && !l1.contains_key(&raw)
                            {
                                missing_ids.push(raw);
                            }
                        }
                    }
                }
                if !missing_ids.is_empty() {
                    missing_ids.sort_unstable();
                    missing_ids.dedup();
                    let mut dec = vec![None; missing_ids.len()];
                    h_arc
                        .decode_term_ids_batch(&missing_ids, &mut dec)
                        .map_err(ExprError::from_storage)?;
                    for (&raw, term_opt) in missing_ids.iter().zip(dec) {
                        if let Some(t) = term_opt {
                            l1.insert(raw, t);
                        }
                    }
                }
                for (offset, row) in wave_slice.iter().enumerate() {
                    if offset & 511 == 511 {
                        worker_checkpoint(abort)?;
                    }
                    let mut keys = Vec::with_capacity(slots_arc.len());
                    for &s_opt in slots_arc.iter() {
                        let k = match s_opt {
                            Some(s) => {
                                extract_key_with_handle(row.get(s), h_arc.as_ref(), &mut l1)?
                            }
                            None => SlotOrderKey::Unbound,
                        };
                        if lease_w.is_some() {
                            batch_bytes =
                                batch_bytes.saturating_add(estimate_order_key_bytes_pub(&k) + 16);
                        }
                        keys.push(k);
                    }
                    if let Some(ref l) = lease_w {
                        if batch_bytes >= 64 * 1024 {
                            l.charge(batch_bytes)?;
                            charged_w.fetch_add(batch_bytes, AtomicOrdering::SeqCst);
                            batch_bytes = 0;
                        }
                    }
                    local.push(KeyedSortRow {
                        row: row.clone(),
                        keys,
                        seq: seq_base + offset as u64,
                    });
                }
                seq_base += wave_slice.len() as u64;
            }
            if let (Some(ref l), true) = (&lease_w, batch_bytes > 0) {
                l.charge(batch_bytes)?;
                charged_w.fetch_add(batch_bytes, AtomicOrdering::SeqCst);
            }
            local.sort_unstable_by(|a, b| {
                cmp_slot_order_rows(&a.keys, &b.keys, &dirs_w)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.seq.cmp(&b.seq))
            });
            *out_w[ci]
                .lock()
                .map_err(|_| ExprError::Value("sort chunk lock".into()))? = local;
            Ok(())
        })?;
        out_chunks
            .iter()
            .map(|m| std::mem::take(&mut *m.lock().unwrap()))
            .collect()
    } else {
        // 含 0xF 或无 Handle：父线程顺序提键为 owned SlotOrderKey（消去全部 0xF 依赖），再并行排序切分块
        let mut parent_chunks = Vec::with_capacity(num_chunks);
        let mut seq = 0u64;
        for slice in raw_rows.chunks(chunk_size) {
            let mut local = Vec::with_capacity(slice.len());
            for row in slice {
                env.tick_checkpoint()?;
                let mut keys = Vec::with_capacity(conditions.len());
                for (expr, _) in conditions {
                    keys.push(eval_slot_order_key(expr, row, &GraphName::Default, env)?);
                }
                if track {
                    let kb: u64 = keys.iter().map(estimate_order_key_bytes_pub).sum();
                    mem.charge(kb + 16)?;
                }
                local.push(KeyedSortRow {
                    row: row.clone(),
                    keys,
                    seq,
                });
                seq += 1;
            }
            parent_chunks.push(local);
        }
        mem.flush_pending()?;
        let chunks_arc: Arc<Vec<Mutex<Vec<KeyedSortRow>>>> =
            Arc::new(parent_chunks.into_iter().map(Mutex::new).collect());
        let cw = Arc::clone(&chunks_arc);
        let dirs_w = Arc::clone(&dirs);
        MorselPool::global().run_wave(num_chunks, workers, move |ci, abort| {
            worker_checkpoint(abort)?;
            let mut ch = cw[ci]
                .lock()
                .map_err(|_| ExprError::Value("sort lock".into()))?;
            ch.sort_unstable_by(|a, b| {
                cmp_slot_order_rows(&a.keys, &b.keys, &dirs_w)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.seq.cmp(&b.seq))
            });
            Ok(())
        })?;
        chunks_arc
            .iter()
            .map(|m| std::mem::take(&mut *m.lock().unwrap()))
            .collect()
    };

    // k-路 BinaryHeap 确定性归并，按逆序存供 pop 输出
    let mut heap = BinaryHeap::with_capacity(sorted_chunks.len());
    for (ci, chunk) in sorted_chunks.iter().enumerate() {
        if let Some(first) = chunk.first() {
            heap.push(MergeItem {
                chunk_idx: ci,
                pos: 0,
                dirs: Arc::clone(&dirs),
                row_ref_keys: first.keys.clone(),
                seq: first.seq,
            });
        }
    }
    let mut merged = Vec::with_capacity(n);
    while let Some(top) = heap.pop() {
        let row = std::mem::replace(
            &mut sorted_chunks[top.chunk_idx][top.pos].row,
            SlotRow::new(0),
        );
        merged.push(row);
        let next_pos = top.pos + 1;
        if let Some(next_item) = sorted_chunks[top.chunk_idx].get(next_pos) {
            heap.push(MergeItem {
                chunk_idx: top.chunk_idx,
                pos: next_pos,
                dirs: Arc::clone(&dirs),
                row_ref_keys: next_item.keys.clone(),
                seq: next_item.seq,
            });
        }
    }
    merged.reverse();
    drop(sorted_chunks);
    drop(worker_charge_guard);
    if track {
        mem.adjust_to((merged.len() as u64) * ((row_len as u64) * 8 + 16))?;
    }
    Ok(merged)
}

fn sort_serial_fallback<G: Graph>(
    raw_rows: Vec<SlotRow>,
    conditions: &[(Expr, bool)],
    dirs: &[bool],
    row_len: usize,
    env: &mut SlotEvalEnv<'_, G>,
    mem: &mut MemoryScopeGuard,
) -> Result<Vec<SlotRow>, ExprError> {
    let track = mem.has_lease();
    let mut keyed = Vec::with_capacity(raw_rows.len());
    for (seq, row) in raw_rows.into_iter().enumerate() {
        env.tick_checkpoint()?;
        let mut keys = Vec::with_capacity(conditions.len());
        for (expr, _) in conditions {
            keys.push(eval_slot_order_key(expr, &row, &GraphName::Default, env)?);
        }
        if track {
            let kb: u64 = keys.iter().map(estimate_order_key_bytes_pub).sum();
            mem.charge(kb + 48)?;
        }
        keyed.push((row, keys, seq as u64));
    }
    mem.flush_pending()?;
    keyed.sort_by(|a, b| {
        cmp_slot_order_rows(&a.1, &b.1, dirs)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.2.cmp(&b.2))
    });
    let out: Vec<SlotRow> = keyed.into_iter().rev().map(|(r, _, _)| r).collect();
    if track {
        mem.adjust_to((out.len() as u64) * ((row_len as u64) * 8 + 16))?;
    }
    Ok(out)
}
