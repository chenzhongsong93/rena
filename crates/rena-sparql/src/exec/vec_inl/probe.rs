//! `#155` `VecInlStream` 批探查、运行期 `@lang` 回退、1:N 切片、`LeftJoin` 与预解码批构造

use super::{ReadyBatch, StageJoinKind, StagePlan, VecInlStage};
use crate::algebra::GraphName;
use crate::error::ExprError;
use crate::exec::guard::{estimate_term_bytes, QueryMemoryLease};
use crate::exec::morsel::worker_checkpoint;
use crate::exec::physical::{canonical_term_for_key, term_has_lang};
use crate::exec::slot::{slot_val_needs_canon_lookup, SlotEvalEnv, SlotRow, SlotVal};
use crate::exec::slot_expr::eval_slot_filter;
use crate::exec::vec_batch::{ColumnBatch, BATCH_CAP, MASK_WORDS};
use rena_rdf::inline_term::decode_inline_term_id;
use rena_rdf::term::Term;
use rena_storage::{Graph, NativeReadHandle, MORSEL_BATCH_CAP};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub(super) struct LeaseCharge {
    lease: Option<Arc<QueryMemoryLease>>,
    bytes: u64,
}

impl LeaseCharge {
    #[inline]
    pub(super) fn empty() -> Self {
        Self {
            lease: None,
            bytes: 0,
        }
    }

    pub(super) fn charge(
        lease: Option<&Arc<QueryMemoryLease>>,
        bytes: u64,
    ) -> Result<Self, ExprError> {
        if let (Some(l), true) = (lease, bytes > 0) {
            l.charge(bytes)?;
            Ok(Self {
                lease: Some(Arc::clone(l)),
                bytes,
            })
        } else {
            Ok(Self::empty())
        }
    }
    pub(super) fn charge_more(&mut self, extra: u64) -> Result<(), ExprError> {
        if let (Some(ref l), true) = (&self.lease, extra > 0) {
            l.charge(extra)?;
            self.bytes = self.bytes.saturating_add(extra);
        }
        Ok(())
    }
}

impl Drop for LeaseCharge {
    fn drop(&mut self) {
        if let (Some(ref l), true) = (&self.lease, self.bytes > 0) {
            l.release_bytes(self.bytes);
            self.bytes = 0;
        }
    }
}

pub(super) fn pop_passing_raw_row<G: Graph>(
    plan: &StagePlan,
    batch: &ColumnBatch,
    active_pos: &mut usize,
    fb_mask: &[u64; MASK_WORDS],
    env: &mut SlotEvalEnv<'_, G>,
    out: &mut SlotRow,
) -> Result<bool, ExprError> {
    while *active_pos < batch.sel.len {
        let phys = batch.sel.get(*active_pos) as usize;
        *active_pos += 1;
        batch.copy_row_into(phys, out);
        if ((fb_mask[phys >> 6] >> (phys & 63)) & 1) != 0 {
            let mut pass = true;
            for f in &plan.tail_filters {
                if !eval_slot_filter(&f.expr, out, &GraphName::Default, env)? {
                    pass = false;
                    break;
                }
            }
            if !pass {
                continue;
            }
        }
        env.row_checkpoint()?;
        return Ok(true);
    }
    Ok(false)
}

#[inline]
fn batch_needs_runtime_lang(
    vals: &[u64],
    handle: &dyn NativeReadHandle,
) -> Result<bool, ExprError> {
    for &raw in vals {
        let sv = SlotVal(raw);
        if sv.is_unbound() {
            continue;
        }
        if sv.is_ephemeral() {
            return Ok(true);
        }
        if slot_val_needs_canon_lookup(sv) {
            let term = handle
                .decode_term_id(raw)
                .map_err(ExprError::from_storage)?
                .ok_or_else(|| ExprError::Storage(format!("missing dict TermId {raw:#x}")))?;
            if term_has_lang(&term) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[inline]
pub(super) fn decode_id_cached(
    raw: u64,
    handle: &dyn NativeReadHandle,
    l1: &mut HashMap<u64, Term>,
) -> Result<Option<Term>, ExprError> {
    if raw == 0 {
        return Ok(None);
    }
    if SlotVal(raw).is_inline() {
        return decode_inline_term_id(raw)
            .map(Some)
            .map_err(|e| ExprError::Storage(e.to_string()));
    }
    if let Some(t) = l1.get(&raw) {
        return Ok(Some(t.clone()));
    }
    let term = handle
        .decode_term_id(raw)
        .map_err(ExprError::from_storage)?
        .ok_or_else(|| ExprError::Storage(format!("missing dict TermId {raw:#x}")))?;
    if l1.len() < 4096 {
        l1.insert(raw, term.clone());
    }
    Ok(Some(term))
}

fn probe_stage_pairs(
    st: &VecInlStage,
    batch: &ColumnBatch,
    handle: &dyn NativeReadHandle,
    pairs_out: &mut Vec<(u16, u64)>,
) -> Result<(), ExprError> {
    pairs_out.clear();
    if batch.is_empty() || st.always_empty {
        return Ok(());
    }
    let mut act_phys = Vec::with_capacity(batch.active_len());
    batch.sel.for_each_idx(|p| act_phys.push(p));

    let mut keys = Vec::with_capacity(act_phys.len() * 2);
    if st.s_bound && st.o_bound {
        let (mut qp, mut rmap) = (
            Vec::with_capacity(act_phys.len()),
            Vec::with_capacity(act_phys.len()),
        );
        for &phys in &act_phys {
            let (sv, ov) = (
                st.s_const
                    .unwrap_or_else(|| st.s_slot.map_or(0, |s| batch.get_raw(s, phys))),
                st.o_const
                    .unwrap_or_else(|| st.o_slot.map_or(0, |o| batch.get_raw(o, phys))),
            );
            if sv != 0 && ov != 0 {
                keys.push(sv);
                keys.push(ov);
                qp.push((sv, ov));
                rmap.push(phys as u16);
            }
        }
        if qp.is_empty() {
            return Ok(());
        }
        if batch_needs_runtime_lang(&keys, handle)? {
            return lang_fallback_scan(st, &act_phys, batch, handle, pairs_out);
        }
        let mut hits = Vec::new();
        handle
            .contains_batch(st.g_id, st.p_ord, &qp, &mut hits)
            .map_err(ExprError::from_storage)?;
        for h in hits {
            let orig = rmap[h as usize];
            pairs_out.push((
                orig,
                st.s_const
                    .unwrap_or_else(|| batch.get_raw(st.s_slot.unwrap_or(0), orig as usize)),
            ));
        }
        return Ok(());
    }

    let (is_spo, mut ckeys, mut kmap) = (
        st.s_bound,
        Vec::with_capacity(act_phys.len()),
        Vec::with_capacity(act_phys.len()),
    );
    for &phys in &act_phys {
        let k = if is_spo {
            st.s_const
                .unwrap_or_else(|| st.s_slot.map_or(0, |s| batch.get_raw(s, phys)))
        } else {
            st.o_const
                .unwrap_or_else(|| st.o_slot.map_or(0, |o| batch.get_raw(o, phys)))
        };
        if k != 0 {
            ckeys.push(k);
            kmap.push(phys as u16);
        }
    }
    if ckeys.is_empty() {
        return Ok(());
    }
    if batch_needs_runtime_lang(&ckeys, handle)? {
        return lang_fallback_scan(st, &act_phys, batch, handle, pairs_out);
    }
    let mut raw_pairs = Vec::new();
    if is_spo {
        handle
            .probe_spo_batch(st.g_id, st.p_ord, &ckeys, &mut raw_pairs)
            .map_err(ExprError::from_storage)?;
    } else {
        handle
            .probe_ops_batch(st.g_id, st.p_ord, &ckeys, &mut raw_pairs)
            .map_err(ExprError::from_storage)?;
    }
    for (li, val) in raw_pairs {
        pairs_out.push((kmap[li as usize], val));
    }
    Ok(())
}

fn lang_fallback_scan(
    st: &VecInlStage,
    act_phys: &[usize],
    batch: &ColumnBatch,
    handle: &dyn NativeReadHandle,
    pairs_out: &mut Vec<(u16, u64)>,
) -> Result<(), ExprError> {
    let morsels = handle
        .split_id_scan_morsels(st.g_id, st.s_const, Some(st.p_ord), st.o_const, 1)
        .map_err(ExprError::from_storage)?;
    let (mut rows_in_pred, mut l1, mut buf) = (
        Vec::new(),
        HashMap::new(),
        [(0u64, 0u32, 0u64); MORSEL_BATCH_CAP],
    );
    for m in &morsels {
        let mut cur = handle.open_morsel_cursor(m);
        loop {
            let n = cur.fill_batch(&mut buf).map_err(ExprError::from_storage)?;
            if n == 0 {
                break;
            }
            for &(s, _, o) in &buf[..n] {
                rows_in_pred.push((
                    s,
                    canonical_term_for_key(&decode_id_cached(s, handle, &mut l1)?.expect("s")),
                    o,
                    canonical_term_for_key(&decode_id_cached(o, handle, &mut l1)?.expect("o")),
                ));
            }
        }
    }
    for &phys in act_phys {
        let sv = st
            .s_const
            .unwrap_or_else(|| st.s_slot.map_or(0, |s| batch.get_raw(s, phys)));
        let ov = st
            .o_const
            .unwrap_or_else(|| st.o_slot.map_or(0, |o| batch.get_raw(o, phys)));
        if (st.s_bound && sv == 0) || (st.o_bound && ov == 0) {
            continue;
        }
        let sc = if st.s_bound {
            decode_id_cached(sv, handle, &mut l1)?.map(|t| canonical_term_for_key(&t))
        } else {
            None
        };
        let oc = if st.o_bound {
            decode_id_cached(ov, handle, &mut l1)?.map(|t| canonical_term_for_key(&t))
        } else {
            None
        };
        for (rs, rsc, ro, roc) in &rows_in_pred {
            if sc.as_ref().is_none_or(|c| c == rsc) && oc.as_ref().is_none_or(|c| c == roc) {
                pairs_out.push((phys as u16, if !st.o_bound { *ro } else { *rs }));
            }
        }
    }
    Ok(())
}

#[inline]
pub(super) fn populate_matched_chunk(
    child: &mut ColumnBatch,
    in_batch: &ColumnBatch,
    st: &VecInlStage,
    chunk: &[(u16, u64)],
    total_slots: usize,
) {
    child.reset_len(chunk.len());
    for (dst_r, &(src_phys, new_val)) in chunk.iter().enumerate() {
        for c in 0..total_slots {
            child.cols[c].0[dst_r] = in_batch.cols[c].0[src_phys as usize];
        }
        if !st.o_bound {
            if let Some(os) = st.o_slot {
                child.cols[os].0[dst_r] = new_val;
            }
        } else if !st.s_bound {
            if let Some(ss) = st.s_slot {
                child.cols[ss].0[dst_r] = new_val;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_unmatched_left(
    plan: &Arc<StagePlan>,
    stage_idx: usize,
    in_batch: &ColumnBatch,
    matched: &[bool; BATCH_CAP],
    child: &mut ColumnBatch,
    l1_decode: &mut HashMap<u64, Term>,
    lease: Option<&Arc<QueryMemoryLease>>,
    abort: &AtomicBool,
    pre_slots: &[Option<usize>],
    out_batches: &mut Vec<ReadyBatch>,
) -> Result<(), ExprError> {
    let mut unm = Vec::new();
    in_batch.sel.for_each_idx(|phys| {
        if !matched[phys] {
            unm.push(phys);
        }
    });
    for chunk in unm.chunks(BATCH_CAP) {
        child.reset_len(chunk.len());
        for (dst_r, &src_phys) in chunk.iter().enumerate() {
            for c in 0..plan.total_slots {
                child.cols[c].0[dst_r] = in_batch.cols[c].0[src_phys];
            }
        }
        for pf in &plan.stages[stage_idx].post_filters {
            child.sel.apply_mask(&pf.eval_batch(child).true_bits);
        }
        if !child.is_empty() {
            process_stage_slice(
                plan,
                stage_idx + 1,
                child,
                l1_decode,
                lease,
                abort,
                pre_slots,
                false,
                out_batches,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn process_stage_slice(
    plan: &Arc<StagePlan>,
    stage_idx: usize,
    in_batch: &ColumnBatch,
    l1_decode: &mut HashMap<u64, Term>,
    lease: Option<&Arc<QueryMemoryLease>>,
    abort: &AtomicBool,
    predecode_slots: &[Option<usize>],
    allow_stage_parallel: bool,
    out_batches: &mut Vec<ReadyBatch>,
) -> Result<(), ExprError> {
    worker_checkpoint(abort)?;
    if in_batch.is_empty() {
        return Ok(());
    }
    if stage_idx >= plan.stages.len() {
        let (mut batch, mut fb_mask) = (in_batch.clone(), [0u64; MASK_WORDS]);
        for f in &plan.tail_filters {
            let tri = f.eval_batch(&batch);
            let mut keep = [0u64; MASK_WORDS];
            for w in 0..MASK_WORDS {
                keep[w] = tri.true_bits[w] | tri.fallback_bits[w];
                fb_mask[w] |= tri.fallback_bits[w];
            }
            batch.sel.apply_mask(&keep);
            if batch.is_empty() {
                return Ok(());
            }
        }
        let active_n = batch.active_len();
        if !predecode_slots.is_empty() && fb_mask.iter().all(|&w| w == 0) {
            let flat: Vec<usize> = predecode_slots.iter().flatten().copied().collect();
            if !batch.any_ephemeral_in_cols(&flat) {
                if l1_decode.len() > 8192 {
                    l1_decode.clear();
                }
                let mut missing_ids: Vec<u64> = Vec::new();
                batch.sel.for_each_idx(|phys| {
                    for &s in &flat {
                        let raw = batch.get_raw(s, phys);
                        if raw != 0 && !SlotVal(raw).is_inline() && !l1_decode.contains_key(&raw) {
                            missing_ids.push(raw);
                        }
                    }
                });
                if !missing_ids.is_empty() {
                    missing_ids.sort_unstable();
                    missing_ids.dedup();
                    let mut dec = vec![None; missing_ids.len()];
                    plan.handle
                        .decode_term_ids_batch(&missing_ids, &mut dec)
                        .map_err(ExprError::from_storage)?;
                    for (&raw, term_opt) in missing_ids.iter().zip(dec) {
                        if let Some(t) = term_opt {
                            l1_decode.insert(raw, t);
                        }
                    }
                }
                let (mut rows, mut bytes, mut err_hit) =
                    (Vec::with_capacity(active_n), (active_n as u64) * 32, None);
                batch.sel.for_each_idx(|phys| {
                    if err_hit.is_some() {
                        return;
                    }
                    let mut dec = Vec::with_capacity(predecode_slots.len());
                    for s_opt in predecode_slots {
                        match s_opt
                            .map(|s| {
                                decode_id_cached(
                                    batch.get_raw(s, phys),
                                    plan.handle.as_ref(),
                                    l1_decode,
                                )
                            })
                            .transpose()
                        {
                            Ok(Some(Some(t))) => {
                                bytes = bytes.saturating_add(estimate_term_bytes(&t) + 16);
                                dec.push(Some(t));
                            }
                            Ok(_) => dec.push(None),
                            Err(e) => {
                                err_hit = Some(e);
                                return;
                            }
                        }
                    }
                    rows.push(dec);
                });
                if let Some(e) = err_hit {
                    return Err(e);
                }
                let charge = LeaseCharge::charge(lease, bytes)?;
                out_batches.push(ReadyBatch::Decoded {
                    rows,
                    pos: 0,
                    charge,
                });
                return Ok(());
            }
        }
        let bytes = if lease.is_some() {
            batch.allocated_bytes()
        } else {
            0
        };
        let charge = LeaseCharge::charge(lease, bytes)?;
        out_batches.push(ReadyBatch::Raw {
            batch,
            active_pos: 0,
            fb_mask,
            charge,
        });
        return Ok(());
    }

    let st = &plan.stages[stage_idx];
    let mut pairs = Vec::new();
    probe_stage_pairs(st, in_batch, plan.handle.as_ref(), &mut pairs)?;
    let pair_bytes = if lease.is_some() {
        (pairs.len() as u64) * 16
    } else {
        0
    };
    let pair_charge = LeaseCharge::charge(lease, pair_bytes)?;
    if allow_stage_parallel
        && st.kind == StageJoinKind::Inner
        && st.left_expr.is_none()
        && stage_idx + 1 < plan.stages.len()
        && pairs.len() >= 2 * BATCH_CAP
    {
        let res = super::fanout::parallel_fanout_chunks(
            plan,
            stage_idx,
            in_batch,
            pairs,
            lease,
            predecode_slots,
            out_batches,
        );
        drop(pair_charge);
        return res;
    }

    let (mut matched, mut child) = (
        [false; BATCH_CAP],
        ColumnBatch::with_row_len(plan.total_slots),
    );
    if let Some(ref le) = st.left_expr {
        let mut fallback_hit = false;
        for (ci, chunk) in pairs.chunks(BATCH_CAP).enumerate() {
            if ci & 1 == 1 {
                worker_checkpoint(abort)?;
            }
            populate_matched_chunk(&mut child, in_batch, st, chunk, plan.total_slots);
            if le.eval_batch(&child).fallback_bits.iter().any(|&w| w != 0) {
                fallback_hit = true;
                break;
            }
        }
        if fallback_hit {
            let mut fb_charge = pair_charge;
            fb_charge.charge_more(in_batch.allocated_bytes())?;
            out_batches.push(ReadyBatch::LeftJoinFallback {
                in_batch: in_batch.clone(),
                pairs,
                stage_idx,
                charge: fb_charge,
            });
            return Ok(());
        }
    }
    for (ci, chunk) in pairs.chunks(BATCH_CAP).enumerate() {
        if ci & 1 == 1 {
            worker_checkpoint(abort)?;
        }
        populate_matched_chunk(&mut child, in_batch, st, chunk, plan.total_slots);
        if let Some(ref le) = st.left_expr {
            child.sel.apply_mask(&le.eval_batch(&child).true_bits);
        }
        if st.kind == StageJoinKind::Left {
            for pos in 0..child.sel.len {
                matched[chunk[child.sel.get(pos) as usize].0 as usize] = true;
            }
        }
        for pf in &st.post_filters {
            child.sel.apply_mask(&pf.eval_batch(&child).true_bits);
        }
        process_stage_slice(
            plan,
            stage_idx + 1,
            &child,
            l1_decode,
            lease,
            abort,
            predecode_slots,
            false,
            out_batches,
        )?;
    }
    drop(pair_charge);
    if st.kind == StageJoinKind::Left {
        emit_unmatched_left(
            plan,
            stage_idx,
            in_batch,
            &matched,
            &mut child,
            l1_decode,
            lease,
            abort,
            predecode_slots,
            out_batches,
        )?;
    }
    Ok(())
}
