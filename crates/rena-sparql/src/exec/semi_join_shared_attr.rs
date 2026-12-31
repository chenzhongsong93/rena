//! Issue `#212` (`RENA-QUERY-I212-03`): 共享属性 `SemiJoin` 双模自适应探测（Path D）。
//!
//! - 匹配对称语序的 `{ c :p_f ?k . ?x :p_f ?k }`（`c` 严限 `TermPat::Iri`，禁 `BlankNode`/`TripleTerm`/`Reified`）；
//! - `F` 与 `cand_x` 使用独立 `f_mem` / `cand_mem` 账本，切换 Mode 2 时丢弃 `cand_x` 绝不误清 `F` 记账；
//! - 全链路复用 `slot_val_needs_canon_lookup || 0xF` 回退（含 `TripleTerm(@lang)` 主语），
//!   `UNBOUND` 精确判断 `right_nonempty`，空 `F` / `NotFound` 排干左支以保留左支静态错。

use crate::algebra::{GraphName, TriplePattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::guard::{current_memory_headroom, MemoryScopeGuard};
use crate::exec::physical::{
    ConcreteGraph, PhysicalOp, RENA_BEST_CANDIDATE, RENA_KNN, RENA_KNN_ANN, RENA_SCORE,
};
use crate::exec::ppr::RENA_PPR;
use crate::exec::slot::{slot_val_needs_canon_lookup, SlotEvalEnv, SlotRow, SlotVal};
use rena_rdf::dict::{is_dict_term_id, is_inline_term_id};
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Graph, ResolvedGraphPred, ResolvedTermId};
use std::collections::HashSet;

const SEMI_SHARED_F_CAP: usize = 32_768;
const SEMI_SHARED_BUILD_CAP: usize = 32_768;
const HEADROOM_RESERVE_BYTES: u64 = 64 * 1024;

#[inline]
fn is_prop_fn(iri: &str) -> bool {
    matches!(
        iri,
        RENA_KNN | RENA_KNN_ANN | RENA_SCORE | RENA_BEST_CANDIDATE | RENA_PPR
    )
}

#[inline]
fn is_lang_or_ephem(val: SlotVal) -> bool {
    slot_val_needs_canon_lookup(val) || val.top_nibble() == 0xF
}

pub(crate) struct SharedAttrSpec {
    c_iri: String,
    pred_iri: String,
    graph: GraphName,
    x_slot: usize,
}

enum ProbeMode {
    EmptyRight,
    Mode1Set {
        cand_x: HashSet<u64>,
        right_nonempty: bool,
    },
    Mode2Spo {
        f_set: HashSet<u64>,
        right_nonempty: Option<bool>,
    },
}

pub(crate) struct SharedAttrProbe {
    spec: SharedAttrSpec,
    g_id: u64,
    p_ord: u32,
    f_mem: MemoryScopeGuard,
    cand_mem: MemoryScopeGuard,
    mode: Option<ProbeMode>,
}

pub(crate) enum SharedProbeResult {
    Matched(bool),
    FallbackToRightKeyTable,
}

/// 尝试将 `SemiJoin` 右子句识别为对称 `{ c :p ?k . ?x :p ?k }`（仅 `anti == false` 且单键）。
pub(crate) fn match_shared_attr_pattern<G: Graph>(
    right_op: &PhysicalOp,
    keys: &[Variable],
    anti: bool,
    env: &SlotEvalEnv<'_, G>,
) -> Option<SharedAttrSpec> {
    if anti || keys.len() != 1 || env.state.analyze.is_some() {
        return None;
    }
    if !env.graph.supports_native_term_ids() {
        return None;
    }
    let key_name = keys[0].0.as_str();
    let (p1, g1, p2, g2) = extract_two_scans(right_op)?;
    if g1 != g2 || !matches!(env.state.effective_default(g1), ConcreteGraph::Single(_)) {
        return None;
    }
    let x_slot = env.state.var_layout.slot_of(key_name)?;
    let (c_iri, pred_iri) =
        check_pair(p1, p2, key_name).or_else(|| check_pair(p2, p1, key_name))?;
    Some(SharedAttrSpec {
        c_iri,
        pred_iri,
        graph: g1.clone(),
        x_slot,
    })
}

fn extract_two_scans(
    op: &PhysicalOp,
) -> Option<(&TriplePattern, &GraphName, &TriplePattern, &GraphName)> {
    match op {
        PhysicalOp::Join { left, right, .. } => {
            let PhysicalOp::IndexScan {
                pattern: p1,
                graph: g1,
            } = left.as_ref()
            else {
                return None;
            };
            let PhysicalOp::IndexScan {
                pattern: p2,
                graph: g2,
            } = right.as_ref()
            else {
                return None;
            };
            Some((p1, g1, p2, g2))
        }
        _ => None,
    }
}

fn check_pair(
    const_pat: &TriplePattern,
    var_pat: &TriplePattern,
    key_name: &str,
) -> Option<(String, String)> {
    // `c` 严限 `TermPat::Iri(_)`，严禁 `BlankNode`/`TripleTerm`/`Reified`
    let TermPat::Iri(c_iri) = &const_pat.s else {
        return None;
    };
    let PredicatePat::Iri(p1) = &const_pat.p else {
        return None;
    };
    let TermPat::Var(k1) = &const_pat.o else {
        return None;
    };
    let TermPat::Var(xv) = &var_pat.s else {
        return None;
    };
    let PredicatePat::Iri(p2) = &var_pat.p else {
        return None;
    };
    let TermPat::Var(k2) = &var_pat.o else {
        return None;
    };
    if p1 != p2 || is_prop_fn(p1) || k1 != k2 || xv != key_name || k1 == xv {
        return None;
    }
    Some((c_iri.clone(), p1.clone()))
}

impl SharedAttrProbe {
    pub(crate) fn new(spec: SharedAttrSpec) -> Self {
        Self {
            spec,
            g_id: 0,
            p_ord: 0,
            f_mem: MemoryScopeGuard::new(),
            cand_mem: MemoryScopeGuard::new(),
            mode: None,
        }
    }

    pub(crate) fn release(&mut self) -> Result<(), ExprError> {
        self.mode = None;
        self.cand_mem.adjust_to(0)?;
        self.f_mem.adjust_to(0)?;
        Ok(())
    }

    fn ensure_init<G: Graph>(&mut self, env: &mut SlotEvalEnv<'_, G>) -> Result<bool, ExprError> {
        if self.mode.is_some() {
            return Ok(true);
        }
        let g_opt = match env.state.effective_default(&self.spec.graph) {
            ConcreteGraph::Single(g) => g,
            ConcreteGraph::Empty => {
                env.check_graph_error()?;
                self.mode = Some(ProbeMode::EmptyRight);
                return Ok(true);
            }
            ConcreteGraph::Complex => return Ok(false),
        };
        let (g_id, p_ord) = match env
            .graph
            .resolve_graph_pred_ids(g_opt, &NamedNode::new(self.spec.pred_iri.as_str()))
        {
            ResolvedGraphPred::Found(g, p) => {
                env.check_graph_error()?;
                (g, p)
            }
            ResolvedGraphPred::NotFound => {
                env.check_graph_error()?;
                self.mode = Some(ProbeMode::EmptyRight);
                return Ok(true);
            }
            ResolvedGraphPred::Unsupported => {
                env.check_graph_error()?;
                return Ok(false);
            }
        };
        let c_term = Term::NamedNode(NamedNode::new(self.spec.c_iri.as_str()));
        let c_id = match env.graph.resolve_term_id(&c_term) {
            ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                env.check_graph_error()?;
                id
            }
            ResolvedTermId::NotFound => {
                env.check_graph_error()?;
                self.mode = Some(ProbeMode::EmptyRight);
                return Ok(true);
            }
            _ => {
                env.check_graph_error()?;
                return Ok(false);
            }
        };
        self.g_id = g_id;
        self.p_ord = p_ord;

        let Some(f_cur) = env
            .graph
            .open_subject_pred_object_id_cursor(g_id, p_ord, c_id)
        else {
            env.check_graph_error()?;
            return Ok(false);
        };
        let mut f_set: HashSet<u64> = HashSet::new();
        let track_f = self.f_mem.has_lease();
        for res in f_cur {
            env.tick_checkpoint()?;
            let k_id = res.map_err(ExprError::from_storage)?;
            if is_lang_or_ephem(SlotVal(k_id)) {
                self.f_mem.adjust_to(0)?;
                return Ok(false);
            }
            if f_set.insert(k_id) {
                if f_set.len() > SEMI_SHARED_F_CAP {
                    self.f_mem.adjust_to(0)?;
                    return Ok(false);
                }
                if track_f {
                    self.f_mem.charge(24)?;
                }
            }
        }
        env.check_graph_error()?;
        if f_set.is_empty() {
            self.f_mem.adjust_to(0)?;
            self.mode = Some(ProbeMode::EmptyRight);
            return Ok(true);
        }

        // Mode 1: 有界 POS 预建 `cand_x: HashSet<u64>`（超限或池紧张切换 Mode 2，保留 `f_mem`）
        let mut cand_x: HashSet<u64> = HashSet::new();
        let mut postings = 0usize;
        let track_c = self.cand_mem.has_lease();
        let mut switch_to_mode2 = false;
        'build: for &f_id in &f_set {
            env.tick_checkpoint()?;
            let Some(x_cur) = env
                .graph
                .open_object_pred_subject_id_cursor(g_id, p_ord, f_id)
            else {
                env.check_graph_error()?;
                self.cand_mem.adjust_to(0)?;
                self.f_mem.adjust_to(0)?;
                return Ok(false);
            };
            for res in x_cur {
                env.tick_checkpoint()?;
                let x_id = res.map_err(ExprError::from_storage)?;
                if is_lang_or_ephem(SlotVal(x_id)) {
                    // 覆盖 RDF 1.2 TripleTerm(@lang) 主语回退
                    self.cand_mem.adjust_to(0)?;
                    self.f_mem.adjust_to(0)?;
                    return Ok(false);
                }
                postings += 1;
                if postings > SEMI_SHARED_BUILD_CAP
                    || (track_c
                        && current_memory_headroom().is_some_and(|h| h < HEADROOM_RESERVE_BYTES))
                {
                    switch_to_mode2 = true;
                    break 'build;
                }
                if cand_x.insert(x_id) && track_c {
                    self.cand_mem.charge(24)?;
                }
            }
            env.check_graph_error()?;
        }

        if switch_to_mode2 {
            drop(cand_x);
            self.cand_mem.adjust_to(0)?;
            self.mode = Some(ProbeMode::Mode2Spo {
                f_set,
                right_nonempty: None,
            });
        } else {
            drop(f_set);
            self.f_mem.adjust_to(0)?;
            let right_nonempty = !cand_x.is_empty();
            self.mode = Some(ProbeMode::Mode1Set {
                cand_x,
                right_nonempty,
            });
        }
        Ok(true)
    }

    pub(crate) fn probe<G: Graph>(
        &mut self,
        left_row: &SlotRow,
        env: &mut SlotEvalEnv<'_, G>,
    ) -> Result<SharedProbeResult, ExprError> {
        if !self.ensure_init(env)? {
            return Ok(SharedProbeResult::FallbackToRightKeyTable);
        }
        let x_val = left_row.get(self.spec.x_slot);
        match self.mode.as_mut().expect("mode initialized") {
            ProbeMode::EmptyRight => Ok(SharedProbeResult::Matched(false)),
            ProbeMode::Mode1Set {
                cand_x,
                right_nonempty,
            } => {
                if x_val.is_unbound() {
                    return Ok(SharedProbeResult::Matched(*right_nonempty));
                }
                if is_lang_or_ephem(x_val) {
                    return Ok(SharedProbeResult::FallbackToRightKeyTable);
                }
                Ok(SharedProbeResult::Matched(cand_x.contains(&x_val.0)))
            }
            ProbeMode::Mode2Spo {
                f_set,
                right_nonempty,
            } => {
                if x_val.is_unbound() {
                    let nonempty = match *right_nonempty {
                        Some(b) => b,
                        None => {
                            let mut any = false;
                            for &f_id in f_set.iter() {
                                env.tick_checkpoint()?;
                                let Some(mut cur) = env.graph.open_object_pred_subject_id_cursor(
                                    self.g_id, self.p_ord, f_id,
                                ) else {
                                    env.check_graph_error()?;
                                    return Ok(SharedProbeResult::FallbackToRightKeyTable);
                                };
                                if let Some(r) = cur.next() {
                                    let _ = r.map_err(ExprError::from_storage)?;
                                    any = true;
                                    break;
                                }
                                env.check_graph_error()?;
                            }
                            *right_nonempty = Some(any);
                            any
                        }
                    };
                    return Ok(SharedProbeResult::Matched(nonempty));
                }
                if is_lang_or_ephem(x_val) {
                    return Ok(SharedProbeResult::FallbackToRightKeyTable);
                }
                let Some(cur) = env
                    .graph
                    .open_subject_pred_object_id_cursor(self.g_id, self.p_ord, x_val.0)
                else {
                    env.check_graph_error()?;
                    return Ok(SharedProbeResult::FallbackToRightKeyTable);
                };
                for res in cur {
                    env.tick_checkpoint()?;
                    let o_id = res.map_err(ExprError::from_storage)?;
                    if f_set.contains(&o_id) {
                        env.check_graph_error()?;
                        return Ok(SharedProbeResult::Matched(true));
                    }
                }
                env.check_graph_error()?;
                Ok(SharedProbeResult::Matched(false))
            }
        }
    }
}
