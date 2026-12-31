//! `#155` `VecAgg`：有界波次分片并行聚合 + 批级 `0xF`/`@lang` 方案 B 无损迁父 + 零 ULP 漂移同步折
//!
//! 核心不变量：
//! 1. **有界波次**：每次仅拉取 `<= W * 1024` 行缓冲；波次结束立即清零，绝不 `O(N)` 留存；
//! 2. **批级 `0xF` + 运行时 `@lang` 守卫**：任一波次在分组/聚集参数列命中 `0xF` 或 `term_has_lang`，
//!    立即将 `Sharded` 表 **O(#groups) 1-to-1 无损迁移**入父 `HashMap<Vec<CanonLangKey>, GroupEntry>`，
//!    并按 `(batch_seq, phys_row)` 顺折后续全部波次；
//! 3. **全局无 `GROUP BY` 零 ULP 漂移契约**：凡含 `SUM`/`AVG`/`DISTINCT`/`GROUP_CONCAT`/`SAMPLE`，
//!    Workers 仅做并行上游拉取与非 `0xF` 数值预解码，由父线程严格按 `(batch_seq, phys_row)`
//!    同步增量折叠 `exact_acc` 与 `f64_acc`（0 ULP 漂移）；
//! 4. **全部 `AggAcc::finalize`**：一律回到父线程 `&mut SlotEvalEnv` 单点收口。

mod acc;

use self::acc::{
    feed_acc_with_handle, merge_ungrouped_pure, mix_hash_u64, wave_needs_parent_fallback,
};
use crate::algebra::{AggExpr, Expr};
use crate::error::ExprError;
use crate::exec::guard::{self, MemoryScopeGuard};
use crate::exec::morsel::{self, worker_checkpoint, MorselPool};
use crate::exec::simd_ops::hash_u64_batch;
use crate::exec::slot::{CanonLangKey, SlotEvalEnv, SlotRow, SlotVal, VarLayout, SLOT_UNBOUND};
use crate::exec::stream::{AggAcc, GroupEntry, RowStream};
use crate::exec::vec_batch::{ColumnBatch, BATCH_CAP};
use rena_storage::Graph;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

const MAX_BATCHES_PER_WAVE: usize = 8;
const PARALLEL_WAVE_MIN_BATCHES: usize = 2;

#[derive(Clone, Copy)]
struct CompiledAggSpec {
    arg_slot: Option<usize>, // None 仅表示 Count(*)
}

/// 检查聚集表达式是否为 `COUNT(*)` 或单变量 `Expr::Variable`（可由 `VecAgg` 批级守卫接管）。
pub(crate) fn is_vec_agg_eligible(aggs: &[(Option<usize>, AggExpr)]) -> bool {
    !aggs.is_empty()
        && aggs.iter().all(|(_, a)| match a {
            AggExpr::Count { expr: None, .. } => true,
            AggExpr::Count { expr: Some(e), .. }
            | AggExpr::Sum { expr: e, .. }
            | AggExpr::Avg { expr: e, .. }
            | AggExpr::Min { expr: e, .. }
            | AggExpr::Max { expr: e, .. }
            | AggExpr::GroupConcat { expr: e, .. }
            | AggExpr::Sample { expr: e, .. } => matches!(e.as_ref(), Expr::Variable(_)),
        })
}

fn build_agg_specs(
    aggs: &[(Option<usize>, AggExpr)],
    layout: &VarLayout,
) -> (Vec<CompiledAggSpec>, Vec<usize>, bool) {
    let mut specs = Vec::with_capacity(aggs.len());
    let mut arg_slots = Vec::new();
    let mut need_parent_fold_ungrouped = false;
    for (_, agg) in aggs {
        let var_expr = match agg {
            AggExpr::Count {
                expr: None,
                distinct,
            } => {
                if *distinct {
                    need_parent_fold_ungrouped = true;
                }
                specs.push(CompiledAggSpec { arg_slot: None });
                continue;
            }
            AggExpr::Count {
                expr: Some(e),
                distinct,
            } => {
                if *distinct {
                    need_parent_fold_ungrouped = true;
                }
                e.as_ref()
            }
            AggExpr::Sum { expr: e, .. }
            | AggExpr::Avg { expr: e, .. }
            | AggExpr::GroupConcat { expr: e, .. }
            | AggExpr::Sample { expr: e, .. } => {
                need_parent_fold_ungrouped = true;
                e.as_ref()
            }
            AggExpr::Min { expr: e, .. } | AggExpr::Max { expr: e, .. } => e.as_ref(),
        };
        let arg_slot = if let Expr::Variable(v) = var_expr {
            layout.slot_of(&v.0)
        } else {
            None
        };
        if let Some(s) = arg_slot {
            if !arg_slots.contains(&s) {
                arg_slots.push(s);
            }
        }
        specs.push(CompiledAggSpec { arg_slot });
    }
    (specs, arg_slots, need_parent_fold_ungrouped)
}

struct ShardState {
    groups: HashMap<Vec<u64>, Vec<AggAcc>>,
}

enum GroupedState {
    Sharded(Vec<ShardState>),
    Migrated(HashMap<Vec<CanonLangKey>, GroupEntry>),
}

/// 在 `GroupStream` 上执行有界波次分片聚合，返回每组 `SlotRow`。
pub(crate) fn execute_vec_agg<G: Graph>(
    input: &mut RowStream<G>,
    group_slots: &[Option<usize>],
    aggs: &[(Option<usize>, AggExpr)],
    env: &mut SlotEvalEnv<'_, G>,
    mem: &mut MemoryScopeGuard,
) -> Result<Vec<SlotRow>, ExprError> {
    let row_len = env.state.var_layout.total_len();
    let handle = env.graph.parallel_read_handle();
    let (specs, arg_slots, need_parent_fold_ungrouped) =
        build_agg_specs(aggs, &env.state.var_layout);
    let mut active_slots: Vec<usize> = group_slots.iter().flatten().copied().collect();
    for s in arg_slots {
        if !active_slots.contains(&s) {
            active_slots.push(s);
        }
    }

    let lease = guard::current_memory_lease();
    let workers = morsel::configured_parallel_workers();
    let tight = guard::current_memory_headroom().is_some_and(|h| h < 16 * 1024 * 1024);
    let wave_limit = if tight {
        1
    } else {
        MAX_BATCHES_PER_WAVE.min(workers * 2).max(2)
    };

    let mut grouped_state = if !group_slots.is_empty() {
        Some(GroupedState::Sharded(
            (0..workers)
                .map(|_| ShardState {
                    groups: HashMap::new(),
                })
                .collect(),
        ))
    } else {
        None
    };
    let mut ungrouped_accs: Vec<AggAcc> = aggs.iter().map(|(_, a)| AggAcc::from_agg(a)).collect();
    let mut tmp_row = SlotRow::new(row_len);
    let worker_charged = Arc::new(AtomicU64::new(0));

    let res = (|| -> Result<(), ExprError> {
        loop {
            let mut wave: Vec<ColumnBatch> = Vec::with_capacity(wave_limit);
            let mut eof = false;
            for _ in 0..wave_limit {
                let mut cb = ColumnBatch::with_row_len(row_len);
                let mut count = 0usize;
                while count < BATCH_CAP {
                    if !input.next_row(env, &mut tmp_row)? {
                        eof = true;
                        break;
                    }
                    env.tick_checkpoint()?;
                    let s = tmp_row.as_slice();
                    for (c, v) in s.iter().enumerate().take(row_len.min(s.len())) {
                        cb.cols[c].0[count] = v.0;
                    }
                    count += 1;
                }
                if count > 0 {
                    cb.reset_len(count);
                    wave.push(cb);
                }
                if eof {
                    break;
                }
            }
            if wave.is_empty() {
                break;
            }

            let need_parent = wave_needs_parent_fallback(&wave, &active_slots, handle.as_deref())?;
            if let Some(ref mut gs) = grouped_state {
                // 若波次含 0xF 或 @lang，执行方案 B O(#groups) 1-to-1 无损迁父！
                if need_parent {
                    if let GroupedState::Sharded(shards) = gs {
                        let mut parent_map = HashMap::new();
                        for shard in shards.drain(..) {
                            for (raw_k, accs) in shard.groups {
                                let canon_k: Vec<CanonLangKey> =
                                    raw_k.iter().map(|&r| CanonLangKey::Direct(r)).collect();
                                let raw_vals: Vec<SlotVal> =
                                    raw_k.into_iter().map(SlotVal).collect();
                                parent_map.insert(canon_k, GroupEntry { raw_vals, accs });
                            }
                        }
                        *gs = GroupedState::Migrated(parent_map);
                    }
                }
                match gs {
                    GroupedState::Sharded(shards) => {
                        let h = handle.as_ref().expect("checked");
                        let n_shards = shards.len();
                        let mut shard_routes: Vec<Vec<(usize, usize, Vec<u64>)>> =
                            (0..n_shards).map(|_| Vec::new()).collect();
                        let mut hashes = [0u64; BATCH_CAP];
                        for (b_idx, cb) in wave.iter().enumerate() {
                            if group_slots.len() == 1 {
                                if let Some(s0) = group_slots[0] {
                                    hash_u64_batch(
                                        cb.cols[s0].as_slice(cb.len),
                                        cb.len,
                                        &mut hashes,
                                    );
                                }
                            }
                            cb.sel.for_each_idx(|phys| {
                                let mut key = Vec::with_capacity(group_slots.len());
                                for &gs_opt in group_slots {
                                    key.push(
                                        gs_opt.map_or(SLOT_UNBOUND.0, |s| cb.get_raw(s, phys)),
                                    );
                                }
                                let h_val = if group_slots.len() == 1 {
                                    hashes[phys]
                                } else {
                                    key.iter().fold(0x9E37_79B9_7F4A_7C15u64, |acc, &v| {
                                        (acc ^ mix_hash_u64(v)).rotate_left(17)
                                    })
                                };
                                shard_routes[(h_val as usize) % n_shards].push((b_idx, phys, key));
                            });
                        }
                        let wave_arc = Arc::new(wave);
                        let specs_arc = Arc::new(specs.clone());
                        let aggs_arc = Arc::new(aggs.to_vec());
                        let shard_locks: Arc<Vec<Mutex<ShardState>>> =
                            Arc::new(shards.drain(..).map(Mutex::new).collect());
                        let shard_locks_w = Arc::clone(&shard_locks);
                        let routes_arc = Arc::new(shard_routes);
                        let h_arc = Arc::clone(h);
                        let lease_c = lease.clone();
                        let wc_c = Arc::clone(&worker_charged);

                        MorselPool::global().run_wave(
                            n_shards,
                            workers.min(n_shards),
                            move |p, abort| {
                                if routes_arc[p].is_empty() {
                                    return Ok(());
                                }
                                let mut sh = shard_locks_w[p]
                                    .lock()
                                    .map_err(|_| ExprError::Value("shard lock".into()))?;
                                let mut dec = HashMap::new();
                                for (i, (b_idx, phys, key)) in routes_arc[p].iter().enumerate() {
                                    if i & 1023 == 1023 {
                                        worker_checkpoint(abort)?;
                                    }
                                    let entry = match sh.groups.entry(key.clone()) {
                                        std::collections::hash_map::Entry::Occupied(e) => {
                                            e.into_mut()
                                        }
                                        std::collections::hash_map::Entry::Vacant(v) => {
                                            if let Some(ref l) = lease_c {
                                                let delta = (key.len() as u64) * 16 + 64;
                                                l.charge(delta)?;
                                                wc_c.fetch_add(
                                                    delta,
                                                    std::sync::atomic::Ordering::SeqCst,
                                                );
                                            }
                                            v.insert(
                                                aggs_arc
                                                    .iter()
                                                    .map(|(_, a)| AggAcc::from_agg(a))
                                                    .collect(),
                                            )
                                        }
                                    };
                                    for (acc, sp) in entry.iter_mut().zip(specs_arc.iter()) {
                                        let vo = sp
                                            .arg_slot
                                            .map(|s| SlotVal(wave_arc[*b_idx].get_raw(s, *phys)));
                                        feed_acc_with_handle(
                                            acc,
                                            vo,
                                            h_arc.as_ref(),
                                            &mut dec,
                                            lease_c.as_deref(),
                                            &wc_c,
                                        )?;
                                    }
                                }
                                Ok(())
                            },
                        )?;
                        for ml in shard_locks.iter() {
                            shards.push(std::mem::replace(
                                &mut *ml.lock().map_err(|_| ExprError::Value("shard".into()))?,
                                ShardState {
                                    groups: HashMap::new(),
                                },
                            ));
                        }
                    }
                    GroupedState::Migrated(parent_map) => {
                        let track = mem.has_lease();
                        for cb in &wave {
                            for phys in 0..cb.sel.len {
                                let r = cb.sel.get(phys) as usize;
                                cb.copy_row_into(r, &mut tmp_row);
                                let mut key = Vec::with_capacity(group_slots.len());
                                let mut raw_vals = Vec::with_capacity(group_slots.len());
                                for &gs_opt in group_slots {
                                    let v = gs_opt.map_or(SLOT_UNBOUND, |s| tmp_row.get(s));
                                    raw_vals.push(v);
                                    key.push(env.canon_key(v)?);
                                }
                                let entry = match parent_map.entry(key) {
                                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                                    std::collections::hash_map::Entry::Vacant(v) => {
                                        if track {
                                            mem.charge((group_slots.len() as u64) * 16 + 64)?;
                                        }
                                        v.insert(GroupEntry {
                                            raw_vals,
                                            accs: aggs
                                                .iter()
                                                .map(|(_, a)| AggAcc::from_agg(a))
                                                .collect(),
                                        })
                                    }
                                };
                                for acc in &mut entry.accs {
                                    acc.feed(&tmp_row, env, mem)?;
                                }
                            }
                        }
                    }
                }
            } else if !need_parent
                && !need_parent_fold_ungrouped
                && wave.len() >= PARALLEL_WAVE_MIN_BATCHES
            {
                let h = Arc::clone(handle.as_ref().expect("h"));
                let wave_arc = Arc::new(wave);
                let specs_arc = Arc::new(specs.clone());
                let aggs_arc = Arc::new(aggs.to_vec());
                let partials: Arc<Vec<Mutex<Option<Vec<AggAcc>>>>> =
                    Arc::new((0..wave_arc.len()).map(|_| Mutex::new(None)).collect());
                let (p_w, l_c, wc_c, h_w) = (
                    Arc::clone(&partials),
                    lease.clone(),
                    Arc::clone(&worker_charged),
                    Arc::clone(&h),
                );

                MorselPool::global().run_wave(
                    wave_arc.len(),
                    workers.min(wave_arc.len()),
                    move |bi, abort| {
                        let mut local: Vec<AggAcc> =
                            aggs_arc.iter().map(|(_, a)| AggAcc::from_agg(a)).collect();
                        let mut dec = HashMap::new();
                        let cb = &wave_arc[bi];
                        for pos in 0..cb.sel.len {
                            if pos & 255 == 255 {
                                worker_checkpoint(abort)?;
                            }
                            let r = cb.sel.get(pos) as usize;
                            for (acc, sp) in local.iter_mut().zip(specs_arc.iter()) {
                                feed_acc_with_handle(
                                    acc,
                                    sp.arg_slot.map(|s| SlotVal(cb.get_raw(s, r))),
                                    h_w.as_ref(),
                                    &mut dec,
                                    l_c.as_deref(),
                                    &wc_c,
                                )?;
                            }
                        }
                        *p_w[bi]
                            .lock()
                            .map_err(|_| ExprError::Value("part lock".into()))? = Some(local);
                        Ok(())
                    },
                )?;
                let mut dec = HashMap::new();
                for item in partials.iter() {
                    if let Some(loc) = item
                        .lock()
                        .map_err(|_| ExprError::Value("part".into()))?
                        .take()
                    {
                        for (dst, src) in ungrouped_accs.iter_mut().zip(loc) {
                            merge_ungrouped_pure(dst, src, h.as_ref(), &mut dec)?;
                        }
                    }
                }
            } else {
                // 按严格 (batch_seq, phys_row) 顺序同步左折（0 ULP 漂移保证！）
                for cb in &wave {
                    for pos in 0..cb.sel.len {
                        let r = cb.sel.get(pos) as usize;
                        cb.copy_row_into(r, &mut tmp_row);
                        for acc in &mut ungrouped_accs {
                            acc.feed(&tmp_row, env, mem)?;
                        }
                    }
                }
            }
            if eof {
                break;
            }
        }
        Ok(())
    })();

    let wc = worker_charged.load(std::sync::atomic::Ordering::SeqCst);
    if let (Some(ref l), true) = (&lease, wc > 0) {
        l.release_bytes(wc);
    }
    res?;
    mem.flush_pending()?;

    let mut out_rows = Vec::new();
    match grouped_state {
        Some(GroupedState::Sharded(shards)) => {
            for shard in shards {
                for (raw_k, accs) in shard.groups {
                    let mut r = SlotRow::new(row_len);
                    for (gs, val) in group_slots.iter().zip(raw_k) {
                        if let Some(s) = *gs {
                            r.set(s, SlotVal(val));
                        }
                    }
                    for ((os, _), acc) in aggs.iter().zip(accs) {
                        let res = acc.finalize(env)?;
                        if let Some(s) = *os {
                            r.set(s, res);
                        }
                    }
                    out_rows.push(r);
                }
            }
        }
        Some(GroupedState::Migrated(map)) => {
            for (_, entry) in map {
                let mut r = SlotRow::new(row_len);
                for (gs, val) in group_slots.iter().zip(entry.raw_vals) {
                    if let Some(s) = *gs {
                        r.set(s, val);
                    }
                }
                for ((os, _), acc) in aggs.iter().zip(entry.accs) {
                    let res = acc.finalize(env)?;
                    if let Some(s) = *os {
                        r.set(s, res);
                    }
                }
                out_rows.push(r);
            }
        }
        None => {
            let mut r = SlotRow::new(row_len);
            for ((os, _), acc) in aggs.iter().zip(ungrouped_accs) {
                let res = acc.finalize(env)?;
                if let Some(s) = *os {
                    r.set(s, res);
                }
            }
            out_rows.push(r);
        }
    }
    Ok(out_rows)
}
