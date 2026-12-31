//! `#155` `VecInlStream` 物理计划编译、模式解析与静态安全守卫

use super::{FusableFrame, StageJoinKind, StagePlan, VecInlRoot, VecInlStage, VecInlStream};
use crate::algebra::GraphName;
use crate::ast::{PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::guard;
use crate::exec::join::JoinAlgorithm;
use crate::exec::morsel;
use crate::exec::physical::{ConcreteGraph, PhysicalOp};
use crate::exec::slot::{SlotEvalEnv, SlotRow};
use crate::exec::stream::{pattern_is_simple_id_scan, term_pat_const_to_term};
use crate::exec::vec_filter::VecPredicate;
use rena_rdf::dict::{is_dict_term_id, is_inline_term_id};
use rena_rdf::term::NamedNode;
use rena_storage::{Graph, ResolvedGraphPred, ResolvedTermId};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

type ResolvedPat = (
    u64,
    u32,
    Option<usize>,
    Option<u64>,
    Option<usize>,
    Option<u64>,
    bool,
);

fn resolve_scan_pattern<G: Graph>(
    pat: &crate::algebra::TriplePattern,
    graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
    allow_miss: bool,
) -> Result<Option<ResolvedPat>, ExprError> {
    if matches!(&pat.s, TermPat::Literal(..)) || !pattern_is_simple_id_scan(pat) {
        return Ok(None);
    }
    if matches!(graph, GraphName::Variable(_) | GraphName::Enumerate { .. }) {
        return Ok(None);
    }
    let PredicatePat::Iri(iri) = &pat.p else {
        return Ok(None);
    };
    let ConcreteGraph::Single(g_opt) = env.state.effective_default(graph) else {
        return Ok(None);
    };
    let g_opt_c = g_opt.cloned();
    let (g_id, p_ord) = match env
        .graph
        .resolve_graph_pred_ids(g_opt_c.as_ref(), &NamedNode::new(iri.as_str()))
    {
        ResolvedGraphPred::Found(g, p) => {
            env.check_graph_error()?;
            (g, p)
        }
        ResolvedGraphPred::NotFound => {
            env.check_graph_error()?;
            return Ok(allow_miss.then_some((0, 0, None, None, None, None, true)));
        }
        ResolvedGraphPred::Unsupported => return Ok(None),
    };
    if matches!(&pat.s, TermPat::Literal(_, _, Some(_), _))
        || matches!(&pat.o, TermPat::Literal(_, _, Some(_), _))
    {
        return Ok(None);
    }
    let s_slot = match &pat.s {
        TermPat::Var(v) => env.state.var_layout.slot_of(v),
        _ => None,
    };
    let o_slot = match &pat.o {
        TermPat::Var(v) => env.state.var_layout.slot_of(v),
        _ => None,
    };
    let resolve_const = |tp: &TermPat| -> Result<(bool, bool, Option<u64>), ExprError> {
        if matches!(tp, TermPat::Var(_)) {
            return Ok((true, false, None));
        }
        let Some(t) = term_pat_const_to_term(tp) else {
            return Ok((false, false, None));
        };
        match env.graph.resolve_term_id(&t) {
            ResolvedTermId::Found(id) if is_dict_term_id(id) || is_inline_term_id(id) => {
                env.check_graph_error()?;
                Ok((true, false, Some(id)))
            }
            ResolvedTermId::NotFound => {
                env.check_graph_error()?;
                Ok((allow_miss, true, None))
            }
            _ => Ok((false, false, None)),
        }
    };
    let (s_ok, s_miss, s_const) = resolve_const(&pat.s)?;
    if !s_ok {
        return Ok(None);
    } else if s_miss {
        return Ok(Some((0, 0, None, None, None, None, true)));
    }
    let (o_ok, o_miss, o_const) = resolve_const(&pat.o)?;
    if !o_ok {
        return Ok(None);
    } else if o_miss {
        return Ok(Some((0, 0, None, None, None, None, true)));
    }
    Ok(Some((g_id, p_ord, s_slot, s_const, o_slot, o_const, false)))
}

/// 尝试融合 `IdScan + Inl/LeftJoin/Filter` 连续前缀，返回 `(VecInlStream, consumed_frames)`。
pub(crate) fn try_fuse_vec_inl<'a, G: Graph>(
    tail: &PhysicalOp,
    spine: &[FusableFrame<'a>],
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<(VecInlStream, usize)>, ExprError> {
    if !morsel::vectorized_enabled()
        || env.state.analyze.is_some()
        || env.state.active_limit_hint.is_some_and(|l| l <= 512)
    {
        return Ok(None);
    }
    let Some(handle) = env.graph.parallel_read_handle() else {
        return Ok(None);
    };
    let PhysicalOp::IndexScan { pattern, graph } = tail else {
        return Ok(None);
    };
    let Some((g_id, p_ord, s_slot, s_const, o_slot, o_const, is_empty)) =
        resolve_scan_pattern(pattern, graph, env, false)?
    else {
        return Ok(None);
    };
    if is_empty {
        return Ok(None);
    }

    let mut root = VecInlRoot {
        g_id,
        p_ord,
        s_slot,
        s_const,
        o_slot,
        o_const,
        same_so: s_slot.is_some() && s_slot == o_slot,
        filters: Vec::new(),
    };
    let mut bound_slots = HashSet::new();
    let mut maybe_bound_slots = HashSet::new();
    if let Some(ss) = s_slot {
        bound_slots.insert(ss);
    }
    if let Some(os) = o_slot {
        bound_slots.insert(os);
    }
    let est_rows = handle
        .estimate_id_scan_count(g_id, s_const, Some(p_ord), o_const)
        .unwrap_or(0) as u64;
    let (layout, mut stages, mut consumed, mut has_inl_or_left) = (
        env.state.var_layout.clone(),
        Vec::<VecInlStage>::new(),
        0usize,
        false,
    );

    for (idx, frame) in spine.iter().enumerate() {
        match frame {
            FusableFrame::Filter { expr, graph: fg } => {
                if !matches!(fg, GraphName::Default) {
                    break;
                }
                let pred = VecPredicate::compile(expr, &layout, Some(handle.as_ref()))?;
                if !pred.is_worker_safe() {
                    break;
                }
                let has_later_join = spine[idx + 1..].iter().any(|f| {
                    matches!(
                        f,
                        FusableFrame::JoinRight { .. } | FusableFrame::LeftJoinRight { .. }
                    )
                });
                if has_later_join && !pred.is_strictly_zero_fallback() {
                    break;
                }
                if let Some(last) = stages.last_mut() {
                    last.post_filters.push(pred);
                } else {
                    root.filters.push(pred);
                }
                consumed += 1;
            }
            FusableFrame::JoinRight { right, algorithm } => {
                let is_inl = matches!(algorithm, JoinAlgorithm::IndexNestedLoop { .. });
                let can_fuse_alg = is_inl
                    || matches!(
                        algorithm,
                        JoinAlgorithm::HashBuildLeftProbeRight { keys }
                            if !keys.is_empty() && est_rows >= super::SMALL_QUERY_THRESHOLD
                    );
                if !can_fuse_alg {
                    break;
                }
                let PhysicalOp::IndexScan {
                    pattern: rp,
                    graph: rg,
                } = right
                else {
                    break;
                };
                let Some((sg, sp, ss, sc, os, oc, false)) =
                    resolve_scan_pattern(rp, rg, env, false)?
                else {
                    break;
                };
                let (sb, ob) = (
                    sc.is_some() || ss.is_some_and(|s| bound_slots.contains(&s)),
                    oc.is_some() || os.is_some_and(|o| bound_slots.contains(&o)),
                );
                if (!sb && ss.is_some_and(|s| maybe_bound_slots.contains(&s)))
                    || (!ob && os.is_some_and(|o| maybe_bound_slots.contains(&o)))
                {
                    break;
                }
                if !sb && !ob {
                    break;
                }
                if let Some(s) = ss {
                    bound_slots.insert(s);
                }
                if let Some(o) = os {
                    bound_slots.insert(o);
                }
                stages.push(VecInlStage {
                    kind: StageJoinKind::Inner,
                    g_id: sg,
                    p_ord: sp,
                    s_slot: ss,
                    s_const: sc,
                    o_slot: os,
                    o_const: oc,
                    s_bound: sb,
                    o_bound: ob,
                    always_empty: false,
                    left_expr: None,
                    post_filters: Vec::new(),
                });
                if is_inl {
                    has_inl_or_left = true;
                }
                consumed += 1;
            }
            FusableFrame::LeftJoinRight {
                right,
                expr,
                graph: lj_g,
            } => {
                if !matches!(lj_g, GraphName::Default) {
                    break;
                }
                let PhysicalOp::IndexScan {
                    pattern: rp,
                    graph: rg,
                } = right
                else {
                    break;
                };
                let left_pred = match expr {
                    Some(e) => {
                        let p = VecPredicate::compile(e, &layout, Some(handle.as_ref()))?;
                        if !p.is_worker_safe() {
                            break;
                        }
                        Some(p)
                    }
                    None => None,
                };
                let Some((sg, sp, ss, sc, os, oc, r_empty)) =
                    resolve_scan_pattern(rp, rg, env, true)?
                else {
                    break;
                };
                if r_empty {
                    stages.push(VecInlStage {
                        kind: StageJoinKind::Left,
                        g_id: 0,
                        p_ord: 0,
                        s_slot: None,
                        s_const: None,
                        o_slot: None,
                        o_const: None,
                        s_bound: true,
                        o_bound: true,
                        always_empty: true,
                        left_expr: None,
                        post_filters: Vec::new(),
                    });
                    has_inl_or_left = true;
                    consumed += 1;
                    continue;
                }
                let (sb, ob) = (
                    sc.is_some() || ss.is_some_and(|s| bound_slots.contains(&s)),
                    oc.is_some() || os.is_some_and(|o| bound_slots.contains(&o)),
                );
                if (!sb && ss.is_some_and(|s| maybe_bound_slots.contains(&s)))
                    || (!ob && os.is_some_and(|o| maybe_bound_slots.contains(&o)))
                {
                    break;
                }
                if !sb && !ob {
                    break;
                }
                if !sb {
                    if let Some(s) = ss {
                        maybe_bound_slots.insert(s);
                    }
                }
                if !ob {
                    if let Some(o) = os {
                        maybe_bound_slots.insert(o);
                    }
                }
                stages.push(VecInlStage {
                    kind: StageJoinKind::Left,
                    g_id: sg,
                    p_ord: sp,
                    s_slot: ss,
                    s_const: sc,
                    o_slot: os,
                    o_const: oc,
                    s_bound: sb,
                    o_bound: ob,
                    always_empty: false,
                    left_expr: left_pred,
                    post_filters: Vec::new(),
                });
                has_inl_or_left = true;
                consumed += 1;
            }
        }
    }

    let tail_filters = if let Some(last) = stages.last_mut() {
        std::mem::take(&mut last.post_filters)
    } else {
        std::mem::take(&mut root.filters)
    };
    if (stages.is_empty() && tail_filters.is_empty()) || (!stages.is_empty() && !has_inl_or_left) {
        return Ok(None);
    }
    let total_slots = env.state.var_layout.total_len();
    Ok(Some((
        VecInlStream {
            plan: Arc::new(StagePlan {
                handle,
                root,
                stages,
                tail_filters,
                total_slots,
                est_rows,
            }),
            proj_slots: Vec::new(),
            limit_hint: None,
            lease: guard::current_memory_lease(),
            initialized: false,
            cursors: Arc::new(Vec::new()),
            queue: VecDeque::new(),
            scratch_row: SlotRow::new(total_slots),
            single_scratch: None,
            finished: false,
        },
        consumed,
    )))
}
