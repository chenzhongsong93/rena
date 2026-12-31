//! Issue `#195`（`RENA-QUERY-I195-02`）Level-0 Morsel 并行原位 Seekable WCOJ。
//!
//! - 通过 `NativeReadHandle::split_id_scan_morsels` 按压缩块边界提取严格互不相交的 Level-0 键域切片 `[v0_min, v0_max]`；
//! - 严守 `SeqCst` / `MorselPool` / `worker_checkpoint` / `!row_checkpoint` / `LeaseGuard` 记账防漏；
//! - 按 Worker 波拉取执行，主线程消费输出并递增 `env.row_checkpoint()?`，保持 `max_records` 与内存上限语义零退化。

use super::order::{HandleFactory, LevelParticipant, ParticipantSpec, SeekWcojBlueprint, SideVal};
use super::{run_dfs_step, LevelState};
use crate::error::ExprError;
use crate::exec::guard::{self, QueryMemoryLease};
use crate::exec::morsel::{self, worker_checkpoint, MorselPool};
use crate::exec::slot::{SlotEvalEnv, SlotRow, SLOT_UNBOUND};
use rena_storage::{Graph, NativeReadHandle};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(not(target_arch = "wasm32"))]
const WCOJ_MORSEL_THRESHOLD: usize = 4096;
#[cfg(not(target_arch = "wasm32"))]
const TIGHT_HEADROOM_BYTES: u64 = 16 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const SMALL_LIMIT_CUTOFF: usize = 512;

struct ParallelChargeGuard {
    lease: Option<Arc<QueryMemoryLease>>,
    bytes: Arc<AtomicU64>,
}

impl Drop for ParallelChargeGuard {
    fn drop(&mut self) {
        let rem = self.bytes.swap(0, Ordering::SeqCst);
        if let (Some(ref l), true) = (&self.lease, rem > 0) {
            l.release_bytes(rem);
        }
    }
}

pub(crate) struct ParallelSeekWcojStream {
    blueprint: SeekWcojBlueprint,
    handle: Arc<dyn NativeReadHandle>,
    ranges: Vec<(u64, u64)>,
    next_range: usize,
    workers: usize,
    total_slots: usize,
    queue: VecDeque<SlotRow>,
    charge_guard: ParallelChargeGuard,
    finished: bool,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn should_use_parallel_wcoj<G: Graph>(
    bp: &SeekWcojBlueprint,
    env: &SlotEvalEnv<'_, G>,
) -> Option<Arc<dyn NativeReadHandle>> {
    if !morsel::vectorized_enabled()
        || morsel::in_morsel_worker()
        || env.state.analyze.is_some()
        || env
            .state
            .active_limit_hint
            .is_some_and(|l| l <= SMALL_LIMIT_CUTOFF)
        || bp.driver_est_rows < WCOJ_MORSEL_THRESHOLD
        || guard::current_memory_headroom().is_some_and(|h| h < TIGHT_HEADROOM_BYTES)
    {
        return None;
    }
    env.graph.parallel_read_handle()
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn should_use_parallel_wcoj<G: Graph>(
    _bp: &SeekWcojBlueprint,
    _env: &SlotEvalEnv<'_, G>,
) -> Option<Arc<dyn NativeReadHandle>> {
    None
}

impl ParallelSeekWcojStream {
    pub(crate) fn open<G: Graph>(
        bp: SeekWcojBlueprint,
        handle: Arc<dyn NativeReadHandle>,
        env: &SlotEvalEnv<'_, G>,
    ) -> Result<Option<Self>, ExprError> {
        let workers = morsel::configured_parallel_workers();
        if workers <= 1 {
            return Ok(None);
        }
        let target_morsels = (workers * 4).clamp(4, 32);
        let (s_arg, p_arg, o_arg, comp_idx) = match &bp.levels[0][0] {
            ParticipantSpec::PosDistinctObj { p_ord, .. } => (None, Some(*p_ord), None, 2usize),
            ParticipantSpec::PosSubjOfKnown {
                p_ord,
                other: SideVal::Const(o),
            } => (None, Some(*p_ord), Some(*o), 3usize),
            ParticipantSpec::SpoProbeSubj { .. } => (None, None, None, 1usize),
            ParticipantSpec::SpoObjOfKnown {
                p_ord,
                other: SideVal::Const(s),
            } => (Some(*s), Some(*p_ord), None, 3usize),
            _ => return Ok(None),
        };
        let splits = handle
            .split_id_scan_morsels(bp.g_id, s_arg, p_arg, o_arg, target_morsels)
            .map_err(ExprError::from_storage)?;

        // 提取 Level-0 键分量枢轴点并生成严格互不相交的 [v0_min, v0_max] 键区间
        let mut pivots: Vec<u64> = splits
            .iter()
            .skip(1)
            .map(|m| m.lo[comp_idx])
            .filter(|&k| k > 0)
            .collect();
        pivots.sort_unstable();
        pivots.dedup();

        if pivots.is_empty() {
            return Ok(None);
        }
        let mut ranges = Vec::with_capacity(pivots.len() + 1);
        let mut cur_lo = 0u64;
        for p in pivots {
            if p > cur_lo {
                ranges.push((cur_lo, p - 1));
                cur_lo = p;
            }
        }
        ranges.push((cur_lo, u64::MAX));
        if ranges.len() <= 1 {
            return Ok(None);
        }

        Ok(Some(Self {
            blueprint: bp,
            handle,
            ranges,
            next_range: 0,
            workers,
            total_slots: env.state.var_layout.total_len(),
            queue: VecDeque::new(),
            charge_guard: ParallelChargeGuard {
                lease: guard::current_memory_lease(),
                bytes: Arc::new(AtomicU64::new(0)),
            },
            finished: false,
        }))
    }

    fn fill_next_wave(&mut self) -> Result<(), ExprError> {
        while self.queue.is_empty() {
            if self.next_range >= self.ranges.len() {
                self.finished = true;
                return Ok(());
            }
            let wave_end = (self.next_range + self.workers).min(self.ranges.len());
            let slice_ranges = self.ranges[self.next_range..wave_end].to_vec();
            self.next_range = wave_end;
            let num_tasks = slice_ranges.len();
            let bp = Arc::new(self.blueprint.clone());
            let handle = Arc::clone(&self.handle);
            let lease = self.charge_guard.lease.clone();
            let charged = Arc::clone(&self.charge_guard.bytes);
            let out_buckets: Arc<Vec<Mutex<Vec<SlotRow>>>> =
                Arc::new((0..num_tasks).map(|_| Mutex::new(Vec::new())).collect());
            let out_w = Arc::clone(&out_buckets);
            let row_slots = self.total_slots;
            let row_est_bytes = (row_slots as u64) * 8 + 24;

            MorselPool::global().run_wave(num_tasks, self.workers, move |ti, abort| {
                worker_checkpoint(abort)?;
                let (v0_min, v0_max) = slice_ranges[ti];
                let factory = HandleFactory(handle.as_ref());
                let mut levels = Vec::with_capacity(bp.num_vars);
                for specs in &bp.levels {
                    let mut parts = Vec::with_capacity(specs.len());
                    for sp in specs {
                        parts.push(LevelParticipant::instantiate(
                            bp.g_id,
                            sp.clone(),
                            &factory,
                        )?);
                    }
                    levels.push(LevelState::new(parts));
                }
                let mut assn = vec![SLOT_UNBOUND.0; bp.num_vars];
                let mut mem = crate::exec::guard::MemoryScopeGuard::new();
                let mut local_rows = Vec::new();
                let mut pending_charge = 0u64;
                let mut steps = 0usize;

                let mut d = 0usize;
                let mut need_enter = true;
                loop {
                    steps += 1;
                    if steps & 255 == 0 {
                        worker_checkpoint(abort)?;
                    }
                    let mut step_cb = || worker_checkpoint(abort);
                    let matched = run_dfs_step(
                        &mut levels,
                        bp.num_vars,
                        &mut d,
                        &mut need_enter,
                        &mut assn,
                        Some((v0_min, v0_max)),
                        &factory,
                        &mut mem,
                        &mut step_cb,
                    )?;
                    if !matched {
                        break;
                    }
                    let mut row = SlotRow::new(row_slots);
                    for (idx, maybe_slot) in bp.var_slots.iter().enumerate() {
                        if let Some(slot) = *maybe_slot {
                            row.set(slot, crate::exec::slot::SlotVal(assn[idx]));
                        }
                    }
                    local_rows.push(row);
                    if let Some(ref l) = lease {
                        pending_charge = pending_charge.saturating_add(row_est_bytes);
                        if pending_charge >= 64 * 1024 {
                            l.charge(pending_charge)?;
                            charged.fetch_add(pending_charge, Ordering::SeqCst);
                            pending_charge = 0;
                        }
                    }
                }
                if let (Some(ref l), true) = (&lease, pending_charge > 0) {
                    l.charge(pending_charge)?;
                    charged.fetch_add(pending_charge, Ordering::SeqCst);
                }
                *out_w[ti]
                    .lock()
                    .map_err(|_| ExprError::Value("wcoj out lock poisoned".into()))? = local_rows;
                Ok(())
            })?;

            for b in out_buckets.iter() {
                let rows = b
                    .lock()
                    .map_err(|_| ExprError::Value("wcoj out lock poisoned".into()))?
                    .drain(..)
                    .collect::<Vec<_>>();
                self.queue.extend(rows);
            }
        }
        Ok(())
    }

    pub(crate) fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.queue.is_empty() {
            if self.finished {
                return Ok(false);
            }
            self.fill_next_wave()?;
        }
        let Some(row) = self.queue.pop_front() else {
            return Ok(false);
        };
        if let Some(ref l) = self.charge_guard.lease {
            let dec = ((self.total_slots as u64) * 8 + 24)
                .min(self.charge_guard.bytes.load(Ordering::SeqCst));
            if dec > 0 {
                self.charge_guard.bytes.fetch_sub(dec, Ordering::SeqCst);
                l.release_bytes(dec);
            }
        }
        out.copy_from_row(&row);
        env.row_checkpoint()?;
        Ok(true)
    }
}
