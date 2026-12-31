//! Issue `#195`（`RENA-QUERY-I195-03`）执行期批量延迟解码与 `AdaptiveSelectBatch` 微批拉取。
//!
//! - 集中收集微批槽位矩阵中去重后的非内联、非 `0xF` 词典 `TermId`，调用 `Graph::decode_term_ids_batch`
//!   合并按 `ordinal`/`str_off` 排序读盘，再按原样大小写与 `0xF`/`0xA..=0xE` 规则组装输出；
//! - `AdaptiveSelectBatch` 从 `32 -> 128 -> 512` 递增拉取，受 `LIMIT` 与 `guard::remaining_records` 钳位，
//!   遇到中途错误先交付已拉取的前缀有效行（`pending_err`），且绝不持有 `Graph` 或 `NativeReadHandle`。

use crate::error::ExprError;
use crate::exec::slot::{SlotEvalEnv, SlotRow, SlotVal};
use rena_rdf::inline_term::decode_inline_term_id;
use rena_rdf::term::Term;
use rena_storage::Graph;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

const WAVE_INITIAL: usize = 32;
const WAVE_MID: usize = 128;
const WAVE_MAX: usize = 512;

#[derive(Default)]
struct FastU64Hasher(u64);

impl Hasher for FastU64Hasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(5) ^ u64::from(b);
            self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        self.0 = z ^ (z >> 31);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<FastU64Hasher>>;

/// 批量解码 `SlotRow` 切片中投影列对应的全部词项。
pub(crate) fn decode_slot_rows_batch<G: Graph>(
    rows: &[SlotRow],
    proj_slots: &[Option<usize>],
    env: &mut SlotEvalEnv<'_, G>,
    out: &mut Vec<Vec<Option<Term>>>,
) -> Result<(), ExprError> {
    out.clear();
    if rows.is_empty() {
        return Ok(());
    }
    if proj_slots.is_empty() {
        out.resize_with(rows.len(), Vec::new);
        return Ok(());
    }
    if rows.len() == 1 && proj_slots.len() == 1 {
        let term = match proj_slots[0] {
            None => None,
            Some(slot) => {
                let sv = rows[0].get(slot);
                if sv.is_unbound() {
                    None
                } else if sv.is_ephemeral() {
                    Some(env.state.ephemeral.get(sv).cloned().ok_or_else(|| {
                        ExprError::Storage(format!("dangling ephemeral slot {:#x}", sv.0))
                    })?)
                } else if sv.is_inline() {
                    Some(
                        decode_inline_term_id(sv.0)
                            .map_err(|e| ExprError::Storage(e.to_string()))?,
                    )
                } else if sv.is_dict() {
                    let t = env.decode_slot(sv)?;
                    env.check_graph_error()?;
                    Some(t)
                } else {
                    Some(env.decode_slot_uncached(sv)?)
                }
            }
        };
        out.push(vec![term]);
        return Ok(());
    }

    let cap_hint = rows.len().min(64);
    let mut miss_ids: Vec<u64> = Vec::with_capacity(cap_hint);
    let mut miss_uses: Vec<u32> = Vec::with_capacity(cap_hint);
    let mut miss_pos: FastU64Map<usize> =
        FastU64Map::with_capacity_and_hasher(cap_hint, Default::default());
    for row in rows {
        for &slot_opt in proj_slots {
            let Some(slot) = slot_opt else {
                continue;
            };
            let sv = row.get(slot);
            if sv.is_unbound() || sv.is_ephemeral() || sv.is_inline() || !sv.is_dict() {
                continue;
            }
            if env.state.decode_cache.get(sv.0).is_some() {
                continue;
            }
            match miss_pos.entry(sv.0) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    miss_uses[*e.get()] += 1;
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    let idx = miss_ids.len();
                    miss_ids.push(sv.0);
                    miss_uses.push(1);
                    e.insert(idx);
                }
            }
        }
    }

    let mut miss_terms: Vec<Option<Term>> = Vec::new();
    if !miss_ids.is_empty() {
        miss_terms.resize(miss_ids.len(), None);
        env.graph
            .decode_term_ids_batch(&miss_ids, &mut miss_terms)
            .map_err(ExprError::from_storage)?;
        env.check_graph_error()?;
        for (&id, term_opt) in miss_ids.iter().zip(miss_terms.iter()) {
            if let Some(term) = term_opt {
                env.state.decode_cache.insert(id, term.clone())?;
            }
        }
    }

    out.reserve(rows.len());
    for row in rows {
        let mut decoded = Vec::with_capacity(proj_slots.len());
        for &slot_opt in proj_slots {
            let Some(slot) = slot_opt else {
                decoded.push(None);
                continue;
            };
            let sv: SlotVal = row.get(slot);
            if sv.is_unbound() {
                decoded.push(None);
                continue;
            }
            if sv.is_ephemeral() {
                let t = env.state.ephemeral.get(sv).cloned().ok_or_else(|| {
                    ExprError::Storage(format!("dangling ephemeral slot {:#x}", sv.0))
                })?;
                decoded.push(Some(t));
                continue;
            }
            if sv.is_inline() {
                let t =
                    decode_inline_term_id(sv.0).map_err(|e| ExprError::Storage(e.to_string()))?;
                decoded.push(Some(t));
                continue;
            }
            if let Some(&idx) = miss_pos.get(&sv.0) {
                miss_uses[idx] -= 1;
                let term_opt = if miss_uses[idx] == 0 {
                    miss_terms[idx].take()
                } else {
                    miss_terms[idx].clone()
                };
                let term = term_opt.ok_or_else(|| {
                    ExprError::Storage(format!("missing dictionary TermId {:#x}", sv.0))
                })?;
                decoded.push(Some(term));
                continue;
            }
            if let Some(cached) = env.state.decode_cache.get(sv.0) {
                decoded.push(Some(cached.clone()));
                continue;
            }
            decoded.push(Some(env.decode_slot_uncached(sv)?));
        }
        out.push(decoded);
    }
    Ok(())
}

/// 面向非原生预解码流算子的自适应微批缓冲（只持有已拥有 `SlotRow` / `Term` 数据，无 `Graph` 句柄）。
pub(crate) struct AdaptiveSelectBatch {
    raw_rows: Vec<SlotRow>,
    decoded_rows: Vec<Vec<Option<Term>>>,
    pos: usize,
    wave_cap: usize,
    eof: bool,
    pending_err: Option<ExprError>,
    scratch: SlotRow,
}

impl AdaptiveSelectBatch {
    pub(crate) fn new(total_slots: usize) -> Self {
        Self {
            raw_rows: Vec::with_capacity(WAVE_INITIAL),
            decoded_rows: Vec::with_capacity(WAVE_INITIAL),
            pos: 0,
            wave_cap: WAVE_INITIAL,
            eof: false,
            pending_err: None,
            scratch: SlotRow::new(total_slots),
        }
    }

    pub(crate) fn next_decoded_row_from<G: Graph, F>(
        &mut self,
        mut pull_next: F,
        proj_slots: &[Option<usize>],
        max_cap_hint: Option<usize>,
        env: &mut SlotEvalEnv<'_, G>,
        out: &mut Vec<Option<Term>>,
    ) -> Result<bool, ExprError>
    where
        F: FnMut(&mut SlotEvalEnv<'_, G>, &mut SlotRow) -> Result<bool, ExprError>,
    {
        if self.pos < self.decoded_rows.len() {
            out.clear();
            std::mem::swap(out, &mut self.decoded_rows[self.pos]);
            self.pos += 1;
            return Ok(true);
        }

        self.decoded_rows.clear();
        self.pos = 0;
        if let Some(err) = self.pending_err.take() {
            return Err(err);
        }
        if self.eof {
            return Ok(false);
        }

        let mut target = self.wave_cap;
        if let Some(c) = max_cap_hint {
            target = target.min(c.max(1));
        }
        if let Some(lim) = env.state.active_limit_hint {
            target = target.min(lim.max(1));
        }
        if let Some(rem) = crate::exec::guard::remaining_records(env.state.rows_seen) {
            if rem == 0 {
                target = 1;
            } else {
                target = target.min(rem as usize);
            }
        }

        self.raw_rows.clear();
        for _ in 0..target {
            match pull_next(env, &mut self.scratch) {
                Ok(true) => self.raw_rows.push(self.scratch.clone()),
                Ok(false) => {
                    self.eof = true;
                    break;
                }
                Err(e) => {
                    self.pending_err = Some(e);
                    break;
                }
            }
        }

        if self.raw_rows.is_empty() {
            if let Some(err) = self.pending_err.take() {
                return Err(err);
            }
            return Ok(false);
        }

        decode_slot_rows_batch(&self.raw_rows, proj_slots, env, &mut self.decoded_rows)?;
        self.raw_rows.clear();
        self.wave_cap = match self.wave_cap {
            WAVE_INITIAL => WAVE_MID,
            _ => WAVE_MAX,
        };

        if self.decoded_rows.is_empty() {
            if let Some(err) = self.pending_err.take() {
                return Err(err);
            }
            return Ok(false);
        }
        out.clear();
        std::mem::swap(out, &mut self.decoded_rows[0]);
        self.pos = 1;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::physical::PhysicalOp;
    use crate::exec::slot::{SlotEnvState, VarLayout};
    use crate::exec::ExecConfig;
    use rena_rdf::inline_term::encode_inline_term_id;
    use rena_rdf::term::{Literal, NamedNode};
    use rena_storage::{Dataset, MemoryDataset};
    use std::sync::Arc;

    #[test]
    fn adaptive_batch_delivers_valid_prefix_rows_before_pending_error() {
        let ds = MemoryDataset::new(0);
        let g = ds.default_graph().unwrap();
        let layout = Arc::new(VarLayout::from_plan(&PhysicalOp::Empty, &["x".to_string()]));
        let mut state = SlotEnvState::new(
            layout,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            false,
            &ExecConfig::default(),
        );
        let mut env = SlotEvalEnv {
            graph: &g,
            state: &mut state,
            embedding_index: None,
            knn_ann_cache: std::rc::Rc::default(),
        };
        let proj = vec![Some(0)];
        let mut batch = AdaptiveSelectBatch::new(1);
        let mut calls = 0usize;
        let mut pull = |_e: &mut SlotEvalEnv<'_, _>, row: &mut SlotRow| {
            calls += 1;
            if calls <= 3 {
                let id = encode_inline_term_id(&Term::Literal(Literal {
                    lexical: (calls * 10).to_string(),
                    datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                    lang: None,
                    dir: None,
                }))
                .unwrap();
                row.set(0, SlotVal(id));
                Ok(true)
            } else {
                Err(ExprError::ResourceLimit("injected mid-wave failure".into()))
            }
        };

        let mut out = Vec::new();
        for expected in ["10", "20", "30"] {
            assert!(batch
                .next_decoded_row_from(&mut pull, &proj, None, &mut env, &mut out)
                .unwrap());
            assert_eq!(
                out[0],
                Some(Term::Literal(Literal {
                    lexical: expected.into(),
                    datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                    lang: None,
                    dir: None,
                }))
            );
        }
        let err = batch
            .next_decoded_row_from(&mut pull, &proj, None, &mut env, &mut out)
            .unwrap_err();
        assert!(matches!(err, ExprError::ResourceLimit(_)));
    }
}
