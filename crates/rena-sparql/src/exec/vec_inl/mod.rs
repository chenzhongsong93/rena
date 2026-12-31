//! `#155` `VecInlStream`：Morsel 并行列块化 `IdScan + InlStage* + LeftJoin* + Filter*` 融合执行引擎
//!
//! 关键安全契约：
//! 1. `TrackingGraph` / `MemoryGraph`（`parallel_read_handle() == None`）、`analyze.is_some()`、变量 `?p`、
//!    `@lang` 常量、多 `FROM`/`UnionView`/`GRAPH ?g` 一律静态拒融退回既有安全路径；
//! 2. 运行期 `@lang` 连接键经 `slot_val_needs_canon_lookup` + `term_has_lang` 检测后回落全谓词
//!    `canonical_term_for_key` 匹配并保留存储原 `@lang` 大小写；
//! 3. `1:N` 扇出按 `<= 1024` 切片、`MemoryScopeGuard` 记账并每 1024 项轮询 `abort`；
//! 4. Worker 绝不递增 `max_records`；仅主线程每次交付行时调 `env.row_checkpoint()?`；
//! 5. 遇 `limit_hint` 或 `headroom < 16 MiB` 自动禁用预解码并收敛 `W <= 2`、每波 1 批；
//! 6. `LeftJoin.expr` 遇运行时 `0xD`/typed 回退自动交付父 `&mut SlotEvalEnv` 精确执行该批。

mod compile;
mod fanout;
mod probe;

pub(crate) use compile::try_fuse_vec_inl;

use self::fanout::{run_cursor_batches, SingleWaveScratch};
use self::probe::{
    emit_unmatched_left, pop_passing_raw_row, populate_matched_chunk, process_stage_slice,
    LeaseCharge,
};
use crate::algebra::GraphName;
use crate::error::ExprError;
use crate::exec::guard::{self, QueryMemoryLease};
use crate::exec::join::JoinAlgorithm;
use crate::exec::morsel::{self, MorselPool};
use crate::exec::physical::PhysicalOp;
use crate::exec::slot::{SlotEvalEnv, SlotRow};
use crate::exec::slot_expr::eval_slot_filter;
use crate::exec::vec_batch::{ColumnBatch, BATCH_CAP, MASK_WORDS};
use crate::exec::vec_filter::VecPredicate;
use rena_rdf::term::Term;
use rena_storage::{Graph, MorselCursor, NativeReadHandle, MORSEL_BATCH_CAP};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const SMALL_QUERY_THRESHOLD: u64 = 4096;
const TIGHT_HEADROOM_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_BATCHES_PER_WAVE: usize = 8;

/// 供 `stream::build_stream_inner_at` 描述可熔断脊柱帧。
pub(crate) enum FusableFrame<'a> {
    Filter {
        expr: &'a crate::algebra::Expr,
        graph: &'a GraphName,
    },
    JoinRight {
        right: &'a PhysicalOp,
        algorithm: &'a JoinAlgorithm,
    },
    LeftJoinRight {
        right: &'a PhysicalOp,
        expr: Option<&'a crate::algebra::Expr>,
        graph: &'a GraphName,
    },
}

#[derive(Clone)]
pub(super) struct VecInlRoot {
    pub(super) g_id: u64,
    pub(super) p_ord: u32,
    pub(super) s_slot: Option<usize>,
    pub(super) s_const: Option<u64>,
    pub(super) o_slot: Option<usize>,
    pub(super) o_const: Option<u64>,
    pub(super) same_so: bool,
    pub(super) filters: Vec<VecPredicate>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StageJoinKind {
    Inner,
    Left,
}

#[derive(Clone)]
pub(super) struct VecInlStage {
    pub(super) kind: StageJoinKind,
    pub(super) g_id: u64,
    pub(super) p_ord: u32,
    pub(super) s_slot: Option<usize>,
    pub(super) s_const: Option<u64>,
    pub(super) o_slot: Option<usize>,
    pub(super) o_const: Option<u64>,
    pub(super) s_bound: bool,
    pub(super) o_bound: bool,
    pub(super) always_empty: bool,
    pub(super) left_expr: Option<VecPredicate>,
    pub(super) post_filters: Vec<VecPredicate>,
}

#[derive(Clone)]
pub(super) struct StagePlan {
    pub(super) handle: Arc<dyn NativeReadHandle>,
    pub(super) root: VecInlRoot,
    pub(super) stages: Vec<VecInlStage>,
    pub(super) tail_filters: Vec<VecPredicate>,
    pub(super) total_slots: usize,
    pub(super) est_rows: u64,
}

enum ReadyBatch {
    Raw {
        batch: ColumnBatch,
        active_pos: usize,
        fb_mask: [u64; MASK_WORDS],
        charge: LeaseCharge,
    },
    Decoded {
        rows: Vec<Vec<Option<Term>>>,
        pos: usize,
        charge: LeaseCharge,
    },
    LeftJoinFallback {
        in_batch: ColumnBatch,
        pairs: Vec<(u16, u64)>,
        stage_idx: usize,
        charge: LeaseCharge,
    },
}

struct CursorSlot {
    cursor: Box<dyn MorselCursor>,
    exhausted: bool,
}

pub(crate) struct VecInlStream {
    plan: Arc<StagePlan>,
    proj_slots: Vec<Option<usize>>,
    limit_hint: Option<usize>,
    lease: Option<Arc<QueryMemoryLease>>,
    initialized: bool,
    cursors: Arc<Vec<Mutex<CursorSlot>>>,
    queue: VecDeque<ReadyBatch>,
    scratch_row: SlotRow,
    single_scratch: Option<SingleWaveScratch>,
    finished: bool,
}

impl VecInlStream {
    pub(crate) fn apply_limit_hint(&mut self, hint: usize) {
        self.limit_hint = Some(match self.limit_hint {
            Some(old) => old.min(hint),
            None => hint,
        });
    }
    pub(crate) fn configure_predecode(&mut self, proj_slots: &[Option<usize>]) {
        self.proj_slots = proj_slots.to_vec();
    }

    fn ensure_cursors(&mut self) -> Result<(), ExprError> {
        if self.initialized {
            return Ok(());
        }
        self.initialized = true;
        let target = if self.plan.est_rows < SMALL_QUERY_THRESHOLD
            || self.limit_hint.is_some_and(|l| l <= 512)
            || !MorselPool::global().has_idle_permits()
        {
            1
        } else {
            (morsel::configured_parallel_workers() * 2).clamp(2, 16)
        };
        let morsels = self
            .plan
            .handle
            .split_id_scan_morsels(
                self.plan.root.g_id,
                self.plan.root.s_const,
                Some(self.plan.root.p_ord),
                self.plan.root.o_const,
                target,
            )
            .map_err(ExprError::from_storage)?;
        if morsels.is_empty() {
            self.finished = true;
            return Ok(());
        }
        self.cursors = Arc::new(
            morsels
                .iter()
                .map(|m| {
                    Mutex::new(CursorSlot {
                        cursor: self.plan.handle.open_morsel_cursor(m),
                        exhausted: false,
                    })
                })
                .collect(),
        );
        Ok(())
    }

    fn fill_next_wave(&mut self, allow_predecode: bool) -> Result<(), ExprError> {
        self.ensure_cursors()?;
        if self.finished {
            return Ok(());
        }
        let m_len = self.cursors.len();
        let tight = self.limit_hint.is_some()
            || guard::current_memory_headroom().is_some_and(|h| h < TIGHT_HEADROOM_BYTES);
        let base_w = morsel::configured_parallel_workers();
        let (max_w, per_wave, predecode) = if self.plan.est_rows < SMALL_QUERY_THRESHOLD
            || self.limit_hint.is_some_and(|l| l <= 512)
        {
            (1, 1, false)
        } else if tight {
            (base_w.min(2), 1, false)
        } else {
            (
                base_w,
                DEFAULT_BATCHES_PER_WAVE,
                allow_predecode && base_w > 1,
            )
        };

        let pre_slots: Vec<Option<usize>> = if predecode {
            self.proj_slots.clone()
        } else {
            Vec::new()
        };
        if m_len == 1 || max_w <= 1 {
            let total_slots = self.plan.total_slots;
            let scratch = self
                .single_scratch
                .get_or_insert_with(|| SingleWaveScratch {
                    l1: HashMap::new(),
                    buf: Box::new([(0u64, 0u32, 0u64); MORSEL_BATCH_CAP]),
                    batch: ColumnBatch::with_row_len(total_slots),
                });
            if scratch.l1.len() > 8192 {
                scratch.l1.clear();
            }
            let allow_stage_parallel = self.limit_hint.is_none()
                && !tight
                && base_w > 1
                && MorselPool::global().has_idle_permits();
            let abort = AtomicBool::new(false);
            let mut prod = Vec::new();
            let mut any_active = false;
            for m_idx in 0..m_len {
                let exhausted = run_cursor_batches(
                    &self.plan,
                    &self.cursors[m_idx],
                    per_wave,
                    self.limit_hint.is_some(),
                    &mut scratch.l1,
                    &mut scratch.buf,
                    &mut scratch.batch,
                    self.lease.as_ref(),
                    &abort,
                    &pre_slots,
                    allow_stage_parallel,
                    &mut prod,
                )?;
                if !exhausted {
                    any_active = true;
                }
            }
            self.queue.extend(prod);
            if self.queue.is_empty() && !any_active {
                self.finished = true;
            }
            return Ok(());
        }
        let pre_slots = Arc::new(pre_slots);
        let (plan, cursors, lease) = (
            Arc::clone(&self.plan),
            Arc::clone(&self.cursors),
            self.lease.clone(),
        );
        let out_ref: Arc<Vec<Mutex<Vec<ReadyBatch>>>> =
            Arc::new((0..m_len).map(|_| Mutex::new(Vec::new())).collect());
        let out_w = Arc::clone(&out_ref);

        MorselPool::global().run_wave(m_len, max_w, move |m_idx, abort| {
            let (mut l1, mut buf, mut batch, mut prod) = (
                HashMap::new(),
                [(0u64, 0u32, 0u64); MORSEL_BATCH_CAP],
                ColumnBatch::with_row_len(plan.total_slots),
                Vec::new(),
            );
            run_cursor_batches(
                &plan,
                &cursors[m_idx],
                per_wave,
                true,
                &mut l1,
                &mut buf,
                &mut batch,
                lease.as_ref(),
                abort,
                &pre_slots,
                false,
                &mut prod,
            )?;
            if !prod.is_empty() {
                out_w[m_idx]
                    .lock()
                    .map_err(|_| ExprError::Value("out lock poisoned".into()))?
                    .extend(prod);
            }
            Ok(())
        })?;

        let mut any_active = false;
        for s in self.cursors.iter() {
            if !s
                .lock()
                .map_err(|_| ExprError::Value("cursor lock poisoned".into()))?
                .exhausted
            {
                any_active = true;
                break;
            }
        }
        for mq in out_ref.iter() {
            self.queue.extend(
                mq.lock()
                    .map_err(|_| ExprError::Value("out lock poisoned".into()))?
                    .drain(..),
            );
        }
        if self.queue.is_empty() && !any_active {
            self.finished = true;
        }
        Ok(())
    }

    fn resolve_left_fallback<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        in_batch: ColumnBatch,
        pairs: Vec<(u16, u64)>,
        stage_idx: usize,
        fb_charge: LeaseCharge,
    ) -> Result<(), ExprError> {
        let st = &self.plan.stages[stage_idx];
        let (mut matched, mut child, mut tmp_row) = (
            [false; BATCH_CAP],
            ColumnBatch::with_row_len(self.plan.total_slots),
            SlotRow::new(self.plan.total_slots),
        );
        let (mut l1, abort, mut out) = (HashMap::new(), AtomicBool::new(false), Vec::new());
        for chunk in pairs.chunks(BATCH_CAP) {
            populate_matched_chunk(&mut child, &in_batch, st, chunk, self.plan.total_slots);
            let mut keep_mask = [0u64; MASK_WORDS];
            for (dst_r, &(src_phys, _)) in chunk.iter().enumerate() {
                let pass = if let Some(ref le) = st.left_expr {
                    child.copy_row_into(dst_r, &mut tmp_row);
                    eval_slot_filter(&le.expr, &tmp_row, &GraphName::Default, env)?
                } else {
                    true
                };
                if pass {
                    keep_mask[dst_r >> 6] |= 1u64 << (dst_r & 63);
                    matched[src_phys as usize] = true;
                }
            }
            child.sel.apply_mask(&keep_mask);
            for pf in &st.post_filters {
                child.sel.apply_mask(&pf.eval_batch(&child).true_bits);
            }
            process_stage_slice(
                &self.plan,
                stage_idx + 1,
                &child,
                &mut l1,
                self.lease.as_ref(),
                &abort,
                &[],
                false,
                &mut out,
            )?;
        }
        emit_unmatched_left(
            &self.plan,
            stage_idx,
            &in_batch,
            &matched,
            &mut child,
            &mut l1,
            self.lease.as_ref(),
            &abort,
            &[],
            &mut out,
        )?;
        drop(fb_charge);
        for b in out.into_iter().rev() {
            self.queue.push_front(b);
        }
        Ok(())
    }

    pub(crate) fn next_predecoded_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        proj_slots: &[Option<usize>],
        buf: &mut Vec<Option<Term>>,
    ) -> Result<Option<bool>, ExprError> {
        if self.proj_slots.is_empty() || proj_slots != self.proj_slots.as_slice() {
            return Ok(None);
        }
        loop {
            while let Some(front) = self.queue.front_mut() {
                match front {
                    ReadyBatch::Decoded { rows, pos, .. } => {
                        if *pos < rows.len() {
                            std::mem::swap(buf, &mut rows[*pos]);
                            *pos += 1;
                            env.row_checkpoint()?;
                            return Ok(Some(true));
                        }
                        if let Some(ReadyBatch::Decoded { charge, .. }) = self.queue.pop_front() {
                            drop(charge);
                        }
                    }
                    ReadyBatch::Raw {
                        batch,
                        active_pos,
                        fb_mask,
                        ..
                    } => {
                        if pop_passing_raw_row(
                            &self.plan,
                            batch,
                            active_pos,
                            fb_mask,
                            env,
                            &mut self.scratch_row,
                        )? {
                            buf.clear();
                            buf.reserve(proj_slots.len());
                            for slot_opt in proj_slots {
                                match slot_opt {
                                    Some(s) => {
                                        let val = self.scratch_row.get(*s);
                                        if val.is_unbound() {
                                            buf.push(None);
                                        } else {
                                            buf.push(Some(env.decode_slot(val)?));
                                        }
                                    }
                                    None => buf.push(None),
                                }
                            }
                            return Ok(Some(true));
                        }
                        if let Some(ReadyBatch::Raw { charge, .. }) = self.queue.pop_front() {
                            drop(charge);
                        }
                    }
                    ReadyBatch::LeftJoinFallback { .. } => {
                        let Some(ReadyBatch::LeftJoinFallback {
                            in_batch,
                            pairs,
                            stage_idx,
                            charge,
                        }) = self.queue.pop_front()
                        else {
                            unreachable!()
                        };
                        self.resolve_left_fallback(env, in_batch, pairs, stage_idx, charge)?;
                    }
                }
            }
            if self.finished {
                return Ok(Some(false));
            }
            let allow_predecode = self.limit_hint.is_none()
                && guard::current_memory_headroom().is_none_or(|h| h >= TIGHT_HEADROOM_BYTES);
            self.fill_next_wave(allow_predecode)?;
        }
    }

    pub(crate) fn next_row<G: Graph>(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        loop {
            while let Some(front) = self.queue.front_mut() {
                match front {
                    ReadyBatch::Raw {
                        batch,
                        active_pos,
                        fb_mask,
                        ..
                    } => {
                        if pop_passing_raw_row(&self.plan, batch, active_pos, fb_mask, env, out)? {
                            return Ok(true);
                        }
                        if let Some(ReadyBatch::Raw { charge, .. }) = self.queue.pop_front() {
                            drop(charge);
                        }
                    }
                    ReadyBatch::LeftJoinFallback { .. } => {
                        let Some(ReadyBatch::LeftJoinFallback {
                            in_batch,
                            pairs,
                            stage_idx,
                            charge,
                        }) = self.queue.pop_front()
                        else {
                            unreachable!()
                        };
                        self.resolve_left_fallback(env, in_batch, pairs, stage_idx, charge)?;
                    }
                    ReadyBatch::Decoded { .. } => {
                        return Err(ExprError::Value(
                            "unexpected decoded batch in next_row".into(),
                        ))
                    }
                }
            }
            if self.finished {
                return Ok(false);
            }
            self.fill_next_wave(false)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::probe::LeaseCharge;
    use crate::exec::guard::GlobalQueryMemoryPool;
    use crate::exec::slot::{flat_join_row_bytes, slot_row_heap_bytes, SlotRow};
    use std::sync::Arc;

    #[test]
    fn lease_charge_more_rolls_back_on_exhaustion_and_slot_bytes_match() {
        let pool = Arc::new(GlobalQueryMemoryPool::new(100_000));
        let lease = pool.try_acquire_lease().unwrap().unwrap();
        let mut charge = LeaseCharge::charge(Some(&lease), 40_000).unwrap();
        assert!(charge.charge_more(70_000).is_err());
        assert_eq!(lease.used_bytes(), 40_000);
        drop(charge);
        assert_eq!(lease.used_bytes(), 0);
        drop(lease);
        assert_eq!(pool.used_bytes(), 0);

        let base = std::mem::size_of::<SlotRow>() as u64;
        assert_eq!(slot_row_heap_bytes(8), base);
        assert_eq!(slot_row_heap_bytes(10), base + 10 * 8 + 16);
        assert_eq!(flat_join_row_bytes(10, 1), base + 10 * 8 + 16 + 16 + 48);
    }
}
