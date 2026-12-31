//! Issue `#145`: 原生 64-bit `SlotVal` / `CanonLangKey` Pull 式 `SemiJoinStream` 与 `AntiJoinStream`。
//!
//! 严格维持不变量 I-4：`SemiJoin` / `AntiJoin` 仅产出 `left` 侧行与槽位，绝不向输出行写入 `right` 独占槽。
//! 三路径自适应探测：Path A（隔离 `scratch SlotRow` `InlStage`）/ Path B（空共享键单次存在探测）/ Path C（`UNDEF` × `right_bound` 多键去重桶）。

use crate::algebra::{GraphName, Variable};
use crate::error::ExprError;
use crate::exec::guard::{estimate_rows_bytes, MemoryScopeGuard, TrackedRows};
use crate::exec::physical::{
    canonical_term_for_key, execute_inner_tracked, term_same_term, ExecCtx, PhysicalOp,
};
use crate::exec::semi_join_shared_attr::{
    match_shared_attr_pattern, SharedAttrProbe, SharedProbeResult,
};
use crate::exec::slot::{CanonLangKey, SlotEvalEnv, SlotRow};
use crate::exec::stream::{try_build_inl_stage, InlGraphTarget, InlStage, RowStream};
use rena_rdf::term::Term;
use rena_storage::Graph;
use std::collections::{HashMap, HashSet};

struct RightKeyTable {
    full_keys: HashSet<Vec<CanonLangKey>>,
    full_list: Vec<Vec<CanonLangKey>>,
    inv_full: Option<Vec<HashMap<CanonLangKey, Vec<usize>>>>,
    partial_seen: HashSet<Vec<Option<CanonLangKey>>>,
    partial_keys: Vec<Vec<Option<CanonLangKey>>>,
    mem: MemoryScopeGuard,
}

impl RightKeyTable {
    fn build<G: Graph>(
        right_op: &PhysicalOp,
        key_slots: &[usize],
        env: &mut SlotEvalEnv<'_, G>,
        depth: usize,
        base_node_id: usize,
    ) -> Result<Self, ExprError> {
        let mut table = Self {
            full_keys: HashSet::new(),
            full_list: Vec::new(),
            inv_full: None,
            partial_seen: HashSet::new(),
            partial_keys: Vec::new(),
            mem: MemoryScopeGuard::new(),
        };
        let mut rs = RowStream::build_at(right_op, env, depth + 1, base_node_id)?;
        let row_len = env.state.var_layout.total_len();
        let mut buf = SlotRow::new(row_len);
        let k_len = key_slots.len();

        while rs.next_row(env, &mut buf)? {
            env.tick_checkpoint()?;
            let mut full = Vec::with_capacity(k_len);
            let mut partial = Vec::with_capacity(k_len);
            let mut all_bound = true;
            for &slot in key_slots {
                let v = buf.get(slot);
                if v.is_unbound() {
                    if all_bound {
                        for ck in &full {
                            partial.push(Some(*ck));
                        }
                        all_bound = false;
                    }
                    partial.push(None);
                } else {
                    let ck = env.canon_key(v)?;
                    if all_bound {
                        full.push(ck);
                    } else {
                        partial.push(Some(ck));
                    }
                }
            }
            if all_bound {
                if table.full_keys.insert(full.clone()) {
                    if table.mem.has_lease() {
                        table.mem.charge((k_len as u64) * 16 + 48)?;
                    }
                    table.full_list.push(full);
                }
            } else if table.partial_seen.insert(partial.clone()) {
                if table.mem.has_lease() {
                    table.mem.charge((k_len as u64) * 24 + 48)?;
                }
                table.partial_keys.push(partial);
            }
            buf.clear();
        }
        table.mem.flush_pending()?;
        Ok(table)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.full_list.is_empty() && self.partial_keys.is_empty()
    }

    fn matches<G: Graph>(
        &mut self,
        row: &SlotRow,
        key_slots: &[usize],
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<bool, ExprError> {
        if self.is_empty() {
            return Ok(false);
        }
        let k_len = key_slots.len();
        let mut probe = Vec::with_capacity(k_len);
        let mut exact = Vec::with_capacity(k_len);
        let mut bound_cnt = 0usize;
        for &slot in key_slots {
            let v = row.get(slot);
            if v.is_unbound() {
                probe.push(None);
            } else {
                let ck = env.canon_key(v)?;
                bound_cnt += 1;
                probe.push(Some(ck));
                if bound_cnt == probe.len() {
                    exact.push(ck);
                }
            }
        }
        if bound_cnt == 0 {
            return Ok(true);
        }
        if bound_cnt == k_len {
            if self.full_keys.contains(&exact) {
                return Ok(true);
            }
            return Ok(self.partial_keys.iter().any(|pk| {
                pk.iter()
                    .zip(exact.iter())
                    .all(|(r_opt, &l_ck)| r_opt.is_none_or(|rk| rk == l_ck))
            }));
        }

        if !self.full_list.is_empty() {
            if self.full_list.len() <= 32 {
                if self.full_list.iter().any(|fk| {
                    fk.iter()
                        .zip(probe.iter())
                        .all(|(&rk, l_opt)| l_opt.is_none_or(|lk| lk == rk))
                }) {
                    return Ok(true);
                }
            } else {
                if self.inv_full.is_none() {
                    let mut inv = vec![HashMap::<CanonLangKey, Vec<usize>>::new(); k_len];
                    for (idx, fk) in self.full_list.iter().enumerate() {
                        for (pos, &rk) in fk.iter().enumerate() {
                            inv[pos].entry(rk).or_default().push(idx);
                        }
                    }
                    if self.mem.has_lease() {
                        self.mem
                            .charge((self.full_list.len() as u64) * (k_len as u64) * 24)?;
                        self.mem.flush_pending()?;
                    }
                    self.inv_full = Some(inv);
                }
                let inv = self.inv_full.as_ref().expect("inv_full initialized");
                let mut best: Option<&Vec<usize>> = None;
                let mut missing_bucket = false;
                for (pos, l_opt) in probe.iter().enumerate() {
                    let Some(lk) = *l_opt else { continue };
                    let Some(bucket) = inv[pos].get(&lk) else {
                        missing_bucket = true;
                        break;
                    };
                    if best.is_none_or(|b| bucket.len() < b.len()) {
                        best = Some(bucket);
                    }
                }
                if !missing_bucket {
                    if let Some(cands) = best {
                        for &idx in cands {
                            let fk = &self.full_list[idx];
                            if fk
                                .iter()
                                .zip(probe.iter())
                                .all(|(&rk, l_opt)| l_opt.is_none_or(|lk| lk == rk))
                            {
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }

        Ok(self.partial_keys.iter().any(|pk| {
            pk.iter()
                .zip(probe.iter())
                .all(|(r_opt, l_opt)| match (r_opt, l_opt) {
                    (Some(rk), Some(lk)) => rk == lk,
                    _ => true,
                })
        }))
    }

    fn clear_and_release(&mut self) -> Result<(), ExprError> {
        self.full_keys.clear();
        self.full_list.clear();
        self.inv_full = None;
        self.partial_seen.clear();
        self.partial_keys.clear();
        self.mem.adjust_to(0)?;
        Ok(())
    }
}

enum SemiJoinPath {
    Inl {
        inl: Box<InlStage>,
        scratch: SlotRow,
    },
    EmptyKeys {
        right_op: PhysicalOp,
        depth: usize,
        base_node_id: usize,
        right_nonempty: Option<bool>,
    },
    MultiKey {
        right_op: PhysicalOp,
        depth: usize,
        base_node_id: usize,
        table: Option<RightKeyTable>,
    },
    SharedAttr {
        probe: Box<SharedAttrProbe>,
        right_op: PhysicalOp,
        depth: usize,
        base_node_id: usize,
    },
}

/// 流式半连接 / 反连接算子（`anti = false` 为 `SemiJoin`，`anti = true` 为 `AntiJoin`）。
pub(crate) struct SemiJoinStream<G: Graph> {
    left: RowStream<G>,
    anti: bool,
    key_slots: Vec<usize>,
    path: SemiJoinPath,
    left_buf: SlotRow,
    exhausted: bool,
}

impl<G: Graph> SemiJoinStream<G> {
    /// 迭代释放子流供 `RowStream::Drop` 调用（防深链栈溢出）。
    pub(crate) fn take_child_streams(&mut self, out: &mut Vec<RowStream<G>>) {
        out.push(std::mem::replace(&mut self.left, RowStream::Exhausted));
    }

    fn finish(&mut self) -> Result<bool, ExprError> {
        self.exhausted = true;
        match &mut self.path {
            SemiJoinPath::Inl { inl, scratch } => {
                inl.clear_probes();
                scratch.clear();
            }
            SemiJoinPath::EmptyKeys { .. } => {}
            SemiJoinPath::MultiKey { table, .. } => {
                if let Some(t) = table.as_mut() {
                    t.clear_and_release()?;
                }
            }
            SemiJoinPath::SharedAttr { probe, .. } => probe.release()?,
        }
        Ok(false)
    }

    pub(crate) fn next_row(
        &mut self,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut SlotRow,
    ) -> Result<bool, ExprError> {
        if self.exhausted {
            return Ok(false);
        }
        loop {
            self.left_buf.clear();
            if !self.left.next_row(env, &mut self.left_buf)? {
                return self.finish();
            }
            env.tick_checkpoint()?;

            let matched = match &mut self.path {
                SemiJoinPath::Inl { inl, scratch } => {
                    scratch.clear();
                    for &slot in &self.key_slots {
                        scratch.set(slot, self.left_buf.get(slot));
                    }
                    inl.prepare_left_probes(scratch, env)?;
                    let hit = inl.pull_matching_triple(scratch, env)?;
                    inl.clear_probes();
                    hit
                }
                SemiJoinPath::EmptyKeys {
                    right_op,
                    depth,
                    base_node_id,
                    right_nonempty,
                } => {
                    if let Some(cached) = *right_nonempty {
                        cached
                    } else {
                        let mut rs = RowStream::build_at(right_op, env, *depth + 1, *base_node_id)?;
                        let mut tmp = SlotRow::new(env.state.var_layout.total_len());
                        let nonempty = rs.next_row(env, &mut tmp)?;
                        *right_nonempty = Some(nonempty);
                        nonempty
                    }
                }
                SemiJoinPath::MultiKey {
                    right_op,
                    depth,
                    base_node_id,
                    table,
                } => {
                    if table.is_none() {
                        *table = Some(RightKeyTable::build(
                            right_op,
                            &self.key_slots,
                            env,
                            *depth,
                            *base_node_id,
                        )?);
                    }
                    let rt = table.as_mut().expect("RightKeyTable initialized");
                    if rt.is_empty() && !self.anti {
                        return self.finish();
                    }
                    rt.matches(&self.left_buf, &self.key_slots, env)?
                }
                SemiJoinPath::SharedAttr {
                    probe,
                    right_op,
                    depth,
                    base_node_id,
                } => match probe.probe(&self.left_buf, env)? {
                    SharedProbeResult::Matched(hit) => hit,
                    SharedProbeResult::FallbackToRightKeyTable => {
                        probe.release()?;
                        let mut rt = RightKeyTable::build(
                            right_op,
                            &self.key_slots,
                            env,
                            *depth,
                            *base_node_id,
                        )?;
                        let hit = if rt.is_empty() && !self.anti {
                            return self.finish();
                        } else {
                            rt.matches(&self.left_buf, &self.key_slots, env)?
                        };
                        let (op, d, bid) = (right_op.clone(), *depth, *base_node_id);
                        self.path = SemiJoinPath::MultiKey {
                            right_op: op,
                            depth: d,
                            base_node_id: bid,
                            table: Some(rt),
                        };
                        hit
                    }
                },
            };

            if matched != self.anti {
                out.copy_from_row(&self.left_buf);
                env.row_checkpoint()?;
                return Ok(true);
            }
        }
    }
}

/// 构建 `RowStream::SemiJoin`（供 `exec/stream.rs` 委托；含可选节点分析坐标）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_semi_join_stream_at<G: Graph>(
    left: RowStream<G>,
    right_op: &PhysicalOp,
    keys: &[Variable],
    _graph: &GraphName,
    anti: bool,
    env: &mut SlotEvalEnv<'_, G>,
    depth: usize,
    right_node_id: usize,
) -> Result<RowStream<G>, ExprError> {
    let key_slots: Vec<usize> = keys
        .iter()
        .filter_map(|v| env.state.var_layout.slot_of(&v.0))
        .collect();
    let row_len = env.state.var_layout.total_len();

    let inl_path = if !key_slots.is_empty() {
        if let PhysicalOp::IndexScan {
            pattern,
            graph: rgraph,
        } = right_op
        {
            try_build_inl_stage(pattern, rgraph, env)?
                .filter(|inl| {
                    matches!(
                        inl.graph_target,
                        InlGraphTarget::Empty | InlGraphTarget::Single(..)
                    ) && (inl.s_slot.is_some_and(|s| key_slots.contains(&s))
                        || inl.o_slot.is_some_and(|o| key_slots.contains(&o))
                        || inl.p_slot.is_some_and(|p| key_slots.contains(&p)))
                })
                .map(|mut inl| {
                    inl.set_analyze(env.state.analyze.clone(), right_node_id);
                    SemiJoinPath::Inl {
                        inl: Box::new(inl),
                        scratch: SlotRow::new(row_len),
                    }
                })
        } else {
            None
        }
    } else {
        None
    };
    let path = if key_slots.is_empty() {
        SemiJoinPath::EmptyKeys {
            right_op: right_op.clone(),
            depth,
            base_node_id: right_node_id,
            right_nonempty: None,
        }
    } else if let Some(p) = inl_path {
        p
    } else if let Some(spec) = match_shared_attr_pattern(right_op, keys, anti, env) {
        SemiJoinPath::SharedAttr {
            probe: Box::new(SharedAttrProbe::new(spec)),
            right_op: right_op.clone(),
            depth,
            base_node_id: right_node_id,
        }
    } else {
        SemiJoinPath::MultiKey {
            right_op: right_op.clone(),
            depth,
            base_node_id: right_node_id,
            table: None,
        }
    };

    Ok(RowStream::SemiJoin(Box::new(SemiJoinStream {
        left,
        anti,
        key_slots,
        path,
        left_buf: SlotRow::new(row_len),
        exhausted: false,
    })))
}

#[inline]
fn bindings_keys_compatible(
    left: &crate::exec::Bindings,
    right: &[Option<Term>],
    keys: &[Variable],
) -> bool {
    for (i, k) in keys.iter().enumerate() {
        if let (Some(lv), Some(rv)) = (left.get(&k.0), right[i].as_ref()) {
            if !term_same_term(lv, rv) {
                return false;
            }
        }
    }
    true
}

/// 传统 `Bindings` 同步回退路径实现（供 `physical::apply_frame_tracked` 委托）。
pub(crate) fn execute_semi_join_bindings<G: Graph>(
    left_tracked: TrackedRows,
    right: &PhysicalOp,
    keys: &[Variable],
    graph: &GraphName,
    anti: bool,
    ctx: &ExecCtx<'_, G>,
    depth: usize,
) -> Result<TrackedRows, ExprError> {
    if left_tracked.rows.is_empty() {
        return Ok(left_tracked);
    }
    let r_ctx = ctx.with_active_graph(graph);
    let right_tracked = execute_inner_tracked(right, &r_ctx, depth + 1, None)?;
    let TrackedRows { rows, mut mem } = left_tracked;
    let track = mem.has_lease();

    if keys.is_empty() {
        let hit = !right_tracked.rows.is_empty();
        drop(right_tracked);
        if hit != anti {
            return Ok(TrackedRows::new(rows, mem));
        }
        if track {
            mem.adjust_to(0)?;
        }
        return Ok(TrackedRows::new(Vec::new(), mem));
    }

    let mut full_set: HashSet<Vec<Term>> = HashSet::new();
    let mut partial_seen: HashSet<Vec<Option<Term>>> = HashSet::new();
    let mut partial_unique: Vec<Vec<Option<Term>>> = Vec::new();
    for rr in &right_tracked.rows {
        ctx.tick_checkpoint()?;
        let mut all_bound = true;
        let mut exact = Vec::with_capacity(keys.len());
        let mut canon_partial = Vec::with_capacity(keys.len());
        for k in keys {
            match rr.get(&k.0) {
                Some(t) => {
                    let ct = canonical_term_for_key(t);
                    if all_bound {
                        exact.push(ct);
                    } else {
                        canon_partial.push(Some(ct));
                    }
                }
                None => {
                    if all_bound {
                        for ct in &exact {
                            canon_partial.push(Some(ct.clone()));
                        }
                        all_bound = false;
                    }
                    canon_partial.push(None);
                }
            }
        }
        if all_bound {
            full_set.insert(exact);
        } else if partial_seen.insert(canon_partial) {
            partial_unique.push(keys.iter().map(|k| rr.get(&k.0).cloned()).collect());
        }
    }
    drop(partial_seen);
    drop(right_tracked);

    let full_list: Vec<Vec<Term>> = if partial_unique.is_empty() && full_set.is_empty() {
        Vec::new()
    } else {
        full_set.iter().cloned().collect()
    };

    let mut out = Vec::with_capacity(rows.len());
    for lrow in rows {
        ctx.tick_checkpoint()?;
        let mut l_full = Vec::with_capacity(keys.len());
        let mut all_bound = true;
        for k in keys {
            if let Some(t) = lrow.get(&k.0) {
                if all_bound {
                    l_full.push(canonical_term_for_key(t));
                }
            } else {
                all_bound = false;
                break;
            }
        }
        let matched = if all_bound {
            full_set.contains(&l_full)
                || partial_unique
                    .iter()
                    .any(|rk| bindings_keys_compatible(&lrow, rk, keys))
        } else {
            partial_unique
                .iter()
                .any(|rk| bindings_keys_compatible(&lrow, rk, keys))
                || full_list.iter().any(|fk| {
                    keys.iter().enumerate().all(|(i, k)| {
                        lrow.get(&k.0)
                            .is_none_or(|lt| canonical_term_for_key(lt) == fk[i])
                    })
                })
        };
        if matched != anti {
            out.push(lrow);
        }
    }
    if track {
        mem.adjust_to(estimate_rows_bytes(&out))?;
    }
    Ok(TrackedRows::new(out, mem))
}
