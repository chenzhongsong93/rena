//! Issue `#195`（`RENA-QUERY-I195-02`）原位 WCOJ 计划编译、独立游标分派与 4 分支 `ProbeLowerBound`。
//!
//! - 每层独占独立 `Box<dyn SeekableKeyCursor>` 实例，同一三元组模式跨多变量层互不干扰；
//! - `POS(const_p, ...)` 作为天然按客/主聚集的 `Driver`，`SPO(target_s, const_p, 0)` 作为 `Probe`；
//! - `ProbeLowerBound` 严格覆盖 `None`、`Match`、`NextLowerBound(s')`（绝不 `+1`）、`p' > const_p -> s'+1`
//!   及 `p' < const_p` 二次重探 + 稠密干扰谓词乒乓阈值切换 `POS` 有序主体集合，杜绝 $O(|R|)$ 退化。

use crate::algebra::{GraphName, TriplePattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::error::ExprError;
use crate::exec::guard::MemoryScopeGuard;
use crate::exec::slot::SlotEvalEnv;
use rena_rdf::dict::{is_dict_term_id, term_id_type};
use rena_rdf::encoded::{TAG_LITERAL_HASH, TAG_TRIPLE_TERM};
use rena_rdf::inline_term::encode_inline_term_id;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Term};
use rena_storage::{
    Graph, NativeReadHandle, ResolvedGraphPred, ResolvedTermId, SeekIndexKind, SeekableKeyCursor,
};

const LOW_P_BOUNCE_LIMIT: usize = 4;
const TOTAL_MISS_BOUNCE_LIMIT: usize = 1024;
const POS_FALLBACK_MAX_RECS: usize = 131_072;

#[derive(Clone, Copy, Debug)]
pub(crate) enum AtomEndpoint {
    Var(usize),
    Const(u64),
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedWcojAtom {
    pub(crate) p_ord: u32,
    pub(crate) s: AtomEndpoint,
    pub(crate) o: AtomEndpoint,
}

pub(crate) enum WcojPlanOutcome {
    Empty,
    Fallback,
    Ready(SeekWcojBlueprint),
}

#[derive(Clone)]
pub(crate) struct SeekWcojBlueprint {
    pub(crate) g_id: u64,
    pub(crate) num_vars: usize,
    pub(crate) var_slots: Vec<Option<usize>>,
    pub(crate) levels: Vec<Vec<ParticipantSpec>>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) driver_est_rows: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SideVal {
    Const(u64),
    Ancestor(usize),
}

#[derive(Clone, Debug)]
pub(crate) enum ParticipantSpec {
    /// `(known_s, p_ord, ?d)` -> `SPO`（点定 prefix 扫，最窄扇出）
    SpoObjOfKnown { p_ord: u32, other: SideVal },
    /// `(?d, p_ord, known_o)` -> `POS`（点定 prefix 扫）
    PosSubjOfKnown { p_ord: u32, other: SideVal },
    /// `(?free, p_ord, ?d)` -> `POS`（按 `?d` 分组连续扫，O(log N) seek 跳重）
    PosDistinctObj { p_ord: u32, hint: usize },
    /// `(?d, p_ord, ?free)` -> `SPO`（含 4 分支 `ProbeLowerBound` 与稀疏防乒乓切换）
    SpoProbeSubj { p_ord: u32, hint: usize },
}

impl ParticipantSpec {
    fn priority_tier(&self) -> (u8, usize) {
        match *self {
            Self::SpoObjOfKnown { .. } | Self::PosSubjOfKnown { .. } => (0, 1),
            Self::PosDistinctObj { hint, .. } => (1, hint),
            Self::SpoProbeSubj { hint, .. } => (2, hint),
        }
    }
}

pub(crate) trait CursorFactory {
    fn open(
        &self,
        g_id: u64,
        kind: SeekIndexKind,
        lo: [u64; 3],
        hi: [u64; 3],
    ) -> Option<Box<dyn SeekableKeyCursor>>;
}

impl<G: Graph> CursorFactory for G {
    fn open(
        &self,
        g_id: u64,
        kind: SeekIndexKind,
        lo: [u64; 3],
        hi: [u64; 3],
    ) -> Option<Box<dyn SeekableKeyCursor>> {
        self.open_seek_wcoj_cursor(g_id, kind, lo, hi)
    }
}

pub(crate) struct HandleFactory<'a>(pub(crate) &'a dyn NativeReadHandle);

impl CursorFactory for HandleFactory<'_> {
    fn open(
        &self,
        g_id: u64,
        kind: SeekIndexKind,
        lo: [u64; 3],
        hi: [u64; 3],
    ) -> Option<Box<dyn SeekableKeyCursor>> {
        self.0.open_seek_wcoj_cursor(g_id, kind, lo, hi)
    }
}

pub(crate) struct LevelParticipant {
    pub(crate) spec: ParticipantSpec,
    cursor: Box<dyn SeekableKeyCursor>,
    pos_cursor: Option<Box<dyn SeekableKeyCursor>>,
    g_id: u64,
    fixed_other: u64,
    low_p_bounces: usize,
    total_misses: usize,
    pos_fallback_checked: bool,
    dense_pos_subjects: Option<Vec<u64>>,
    dense_pos_idx: usize,
}

impl LevelParticipant {
    pub(crate) fn instantiate(
        g_id: u64,
        spec: ParticipantSpec,
        factory: &dyn CursorFactory,
    ) -> Result<Self, ExprError> {
        let (kind, lo, hi) = match &spec {
            ParticipantSpec::SpoObjOfKnown { .. } | ParticipantSpec::SpoProbeSubj { .. } => {
                (SeekIndexKind::Spo, [0; 3], [u64::MAX; 3])
            }
            ParticipantSpec::PosSubjOfKnown { p_ord, .. }
            | ParticipantSpec::PosDistinctObj { p_ord, .. } => (
                SeekIndexKind::Pos,
                [*p_ord as u64, 0, 0],
                [*p_ord as u64, u64::MAX, u64::MAX],
            ),
        };
        let cursor = factory.open(g_id, kind, lo, hi).ok_or_else(|| {
            ExprError::Storage("failed to open native seek cursor for WCOJ".into())
        })?;
        Ok(Self {
            spec,
            cursor,
            pos_cursor: None,
            g_id,
            fixed_other: 0,
            low_p_bounces: 0,
            total_misses: 0,
            pos_fallback_checked: false,
            dense_pos_subjects: None,
            dense_pos_idx: 0,
        })
    }

    pub(crate) fn reset_for_prefix(&mut self, assn: &[u64], bound_override: Option<(u64, u64)>) {
        self.low_p_bounces = 0;
        self.total_misses = 0;
        self.dense_pos_idx = 0;
        let resolve_side = |s: SideVal| match s {
            SideVal::Const(c) => c,
            SideVal::Ancestor(idx) => assn[idx],
        };
        let (v_lo, v_hi) = bound_override.unwrap_or((0, u64::MAX));
        match &self.spec {
            ParticipantSpec::SpoObjOfKnown { p_ord, other } => {
                self.fixed_other = resolve_side(*other);
                self.cursor.reset_bounds(
                    [self.fixed_other, *p_ord as u64, v_lo],
                    [self.fixed_other, *p_ord as u64, v_hi],
                );
            }
            ParticipantSpec::PosSubjOfKnown { p_ord, other } => {
                self.fixed_other = resolve_side(*other);
                self.cursor.reset_bounds(
                    [*p_ord as u64, self.fixed_other, v_lo],
                    [*p_ord as u64, self.fixed_other, v_hi],
                );
            }
            ParticipantSpec::PosDistinctObj { p_ord, .. } => {
                self.cursor
                    .reset_bounds([*p_ord as u64, v_lo, 0], [*p_ord as u64, v_hi, u64::MAX]);
            }
            ParticipantSpec::SpoProbeSubj { p_ord, .. } => {
                self.cursor
                    .reset_bounds([v_lo, *p_ord as u64, 0], [v_hi, *p_ord as u64, u64::MAX]);
            }
        }
    }

    fn try_switch_pos_subjects(
        &mut self,
        p_ord: u32,
        factory: &dyn CursorFactory,
        mem: &mut MemoryScopeGuard,
    ) -> Result<bool, ExprError> {
        if self.pos_fallback_checked {
            return Ok(self.dense_pos_subjects.is_some());
        }
        self.pos_fallback_checked = true;
        if self.pos_cursor.is_none() {
            self.pos_cursor = factory.open(
                self.g_id,
                SeekIndexKind::Pos,
                [p_ord as u64, 0, 0],
                [p_ord as u64, u64::MAX, u64::MAX],
            );
        }
        let Some(ref mut pc) = self.pos_cursor else {
            return Ok(false);
        };
        let hint = pc
            .count_range_hint([p_ord as u64, 0, 0], [p_ord as u64, u64::MAX, u64::MAX])
            .map_err(ExprError::from_storage)?;
        if hint > POS_FALLBACK_MAX_RECS {
            return Ok(false);
        }
        let mut subjs = Vec::with_capacity(hint.min(1024));
        let mut cur = pc
            .seek_ge([p_ord as u64, 0, 0])
            .map_err(ExprError::from_storage)?;
        while let Some([_, _, s]) = cur {
            subjs.push(s);
            cur = pc.next_key().map_err(ExprError::from_storage)?;
        }
        subjs.sort_unstable();
        subjs.dedup();
        if mem.has_lease() && !subjs.is_empty() {
            mem.charge((subjs.len() as u64) * 8 + 32)?;
        }
        self.dense_pos_subjects = Some(subjs);
        self.dense_pos_idx = 0;
        Ok(true)
    }

    pub(crate) fn seek_ge_var(
        &mut self,
        mut target: u64,
        factory: &dyn CursorFactory,
        mem: &mut MemoryScopeGuard,
        on_step: &mut dyn FnMut() -> Result<(), ExprError>,
    ) -> Result<Option<u64>, ExprError> {
        match &self.spec {
            ParticipantSpec::SpoObjOfKnown { p_ord, .. } => {
                let res = self
                    .cursor
                    .seek_ge([self.fixed_other, *p_ord as u64, target])
                    .map_err(ExprError::from_storage)?;
                Ok(res.map(|[_, _, o]| o))
            }
            ParticipantSpec::PosSubjOfKnown { p_ord, .. } => {
                let res = self
                    .cursor
                    .seek_ge([*p_ord as u64, self.fixed_other, target])
                    .map_err(ExprError::from_storage)?;
                Ok(res.map(|[_, _, s]| s))
            }
            ParticipantSpec::PosDistinctObj { p_ord, .. } => {
                let res = self
                    .cursor
                    .seek_ge([*p_ord as u64, target, 0])
                    .map_err(ExprError::from_storage)?;
                Ok(res.map(|[_, o, _]| o))
            }
            ParticipantSpec::SpoProbeSubj { p_ord, .. } => {
                let p_ord = *p_ord;
                let mut iter_step = 0usize;
                loop {
                    iter_step += 1;
                    if iter_step & 63 == 0 {
                        on_step()?;
                    }
                    if let Some(ref sorted) = self.dense_pos_subjects {
                        let rel = sorted[self.dense_pos_idx..].partition_point(|&s| s < target);
                        self.dense_pos_idx += rel;
                        return Ok(sorted.get(self.dense_pos_idx).copied());
                    }
                    let Some([s, p, _]) = self
                        .cursor
                        .seek_ge([target, p_ord as u64, 0])
                        .map_err(ExprError::from_storage)?
                    else {
                        return Ok(None);
                    };
                    let p_u64 = p_ord as u64;
                    if p == p_u64 {
                        self.low_p_bounces = 0;
                        return Ok(Some(s));
                    }
                    if p > p_u64 {
                        let Some(next_s) = s.checked_add(1) else {
                            return Ok(None);
                        };
                        target = next_s;
                        self.low_p_bounces = 0;
                        self.total_misses += 1;
                    } else {
                        self.low_p_bounces += 1;
                        self.total_misses += 1;
                        target = s;
                    }
                    if (self.low_p_bounces > LOW_P_BOUNCE_LIMIT
                        || self.total_misses >= TOTAL_MISS_BOUNCE_LIMIT)
                        && self.try_switch_pos_subjects(p_ord, factory, mem)?
                    {
                        continue;
                    }
                }
            }
        }
    }
}

fn literal_term_from_pat(
    lex: &str,
    dt: Option<&str>,
    lang: Option<&str>,
    dir: Option<BaseDir>,
) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: dt.map(NamedNode::new),
        lang: lang.map(str::to_string),
        dir,
    })
}

fn resolve_const_pat_id<G: Graph>(
    tp: &TermPat,
    graph: &G,
    supports_inline: bool,
) -> Result<Option<Option<u64>>, ExprError> {
    let term = match tp {
        TermPat::Iri(iri) => Term::NamedNode(NamedNode::new(iri.as_str())),
        TermPat::BlankNode(b) => Term::BlankNode(b.clone()),
        TermPat::Literal(lex, dt, lang, dir) => {
            if lang.is_some() {
                return Ok(None);
            }
            literal_term_from_pat(
                lex,
                dt.as_ref().map(|d| d.0.as_str()),
                lang.as_deref(),
                *dir,
            )
        }
        TermPat::TripleTerm(_) | TermPat::Reified(_) | TermPat::Var(_) => return Ok(None),
    };
    if supports_inline {
        if let Some(inline_id) = encode_inline_term_id(&term) {
            return Ok(Some(Some(inline_id)));
        }
    }
    match graph.resolve_term_id(&term) {
        ResolvedTermId::Found(id) => Ok(Some(Some(id))),
        ResolvedTermId::NotFound => Ok(Some(None)),
        ResolvedTermId::Unsupported => Ok(None),
    }
}

fn pred_has_potential_lang_or_tt(
    cursor: &mut dyn SeekableKeyCursor,
    p_ord: u32,
) -> Result<bool, ExprError> {
    // dict type_tag 占 bits 63..61 (`<< 61`)：TAG_LITERAL_HASH(3) 在 0x6000..=0x7FFF，TAG_TRIPLE_TERM(4) 在 0x8000..=0x9FFF
    let lo_obj = (TAG_LITERAL_HASH as u64) << 61;
    let hi_obj = (5u64 << 61) - 1;
    cursor.reset_bounds([p_ord as u64, lo_obj, 0], [p_ord as u64, hi_obj, u64::MAX]);
    if let Some([_, o, _]) = cursor
        .seek_ge([p_ord as u64, lo_obj, 0])
        .map_err(ExprError::from_storage)?
    {
        if is_dict_term_id(o) && matches!(term_id_type(o), TAG_LITERAL_HASH | TAG_TRIPLE_TERM) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn compile_seek_wcoj_blueprint<G: Graph>(
    atoms: &[TriplePattern],
    var_order: &[Variable],
    graph_name: &GraphName,
    single_g_opt: Option<&NamedNode>,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<WcojPlanOutcome, ExprError> {
    let num_vars = var_order.len();
    let var_slots: Vec<Option<usize>> = var_order
        .iter()
        .map(|v| env.state.var_layout.slot_of(&v.0))
        .collect();
    let var_pos = |name: &str| var_order.iter().position(|v| v.0 == name);
    let inline_ok = env.graph.supports_inline_ordered_scalars();

    let mut resolved = Vec::with_capacity(atoms.len());
    let mut g_id_common: Option<u64> = None;
    let mut obj_join_preds: Vec<u32> = Vec::new();
    let mut has_s_join = false;

    for atom in atoms {
        let PredicatePat::Iri(p_iri) = &atom.p else {
            return Ok(WcojPlanOutcome::Fallback);
        };
        let p_nn = NamedNode::new(p_iri.as_str());
        let (gid, p_ord) = match env.graph.resolve_graph_pred_ids(single_g_opt, &p_nn) {
            ResolvedGraphPred::Found(g, p) => (g, p),
            ResolvedGraphPred::NotFound => return Ok(WcojPlanOutcome::Empty),
            ResolvedGraphPred::Unsupported => return Ok(WcojPlanOutcome::Fallback),
        };
        env.check_graph_error()?;
        if let Some(prev_g) = g_id_common {
            if prev_g != gid {
                return Ok(WcojPlanOutcome::Fallback);
            }
        } else {
            g_id_common = Some(gid);
        }
        let s_ep = match &atom.s {
            TermPat::Var(v) => match var_pos(v) {
                Some(idx) => AtomEndpoint::Var(idx),
                None => return Ok(WcojPlanOutcome::Fallback),
            },
            other => match resolve_const_pat_id(other, env.graph, inline_ok)? {
                Some(Some(id)) => AtomEndpoint::Const(id),
                Some(None) => return Ok(WcojPlanOutcome::Empty),
                None => return Ok(WcojPlanOutcome::Fallback),
            },
        };
        let o_ep = match &atom.o {
            TermPat::Var(v) => match var_pos(v) {
                Some(idx) => AtomEndpoint::Var(idx),
                None => return Ok(WcojPlanOutcome::Fallback),
            },
            other => match resolve_const_pat_id(other, env.graph, inline_ok)? {
                Some(Some(id)) => AtomEndpoint::Const(id),
                Some(None) => return Ok(WcojPlanOutcome::Empty),
                None => return Ok(WcojPlanOutcome::Fallback),
            },
        };
        if let (AtomEndpoint::Var(sv), AtomEndpoint::Var(ov)) = (s_ep, o_ep) {
            if sv == ov {
                return Ok(WcojPlanOutcome::Fallback);
            }
        }
        if matches!(o_ep, AtomEndpoint::Var(_)) {
            obj_join_preds.push(p_ord);
        }
        if matches!(s_ep, AtomEndpoint::Var(_)) {
            has_s_join = true;
        }
        resolved.push(ResolvedWcojAtom {
            p_ord,
            s: s_ep,
            o: o_ep,
        });
    }

    let _ = graph_name;
    let Some(g_id) = g_id_common else {
        return Ok(WcojPlanOutcome::Empty);
    };

    // O(log N) @lang / TripleTerm 前置比特位探测
    obj_join_preds.sort_unstable();
    obj_join_preds.dedup();
    if let Some(mut pos_probe) =
        env.graph
            .open_seek_wcoj_cursor(g_id, SeekIndexKind::Pos, [0; 3], [u64::MAX; 3])
    {
        for &p_ord in &obj_join_preds {
            if pred_has_potential_lang_or_tt(pos_probe.as_mut(), p_ord)? {
                return Ok(WcojPlanOutcome::Fallback);
            }
        }
    } else {
        return Ok(WcojPlanOutcome::Fallback);
    }
    if has_s_join {
        let tt_lo = (TAG_TRIPLE_TERM as u64) << 61;
        let tt_hi = (5u64 << 61) - 1;
        if let Some(mut spo_probe) = env.graph.open_seek_wcoj_cursor(
            g_id,
            SeekIndexKind::Spo,
            [tt_lo, 0, 0],
            [tt_hi, u64::MAX, u64::MAX],
        ) {
            if spo_probe
                .seek_ge([tt_lo, 0, 0])
                .map_err(ExprError::from_storage)?
                .is_some()
            {
                return Ok(WcojPlanOutcome::Fallback);
            }
        }
    }

    // 预估各谓词基数，择小为 Driver
    let mut pred_counts: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    let count_cursor = env
        .graph
        .open_seek_wcoj_cursor(g_id, SeekIndexKind::Pos, [0; 3], [u64::MAX; 3])
        .ok_or_else(|| ExprError::Storage("missing seek cursor".into()))?;
    for a in &resolved {
        if let std::collections::hash_map::Entry::Vacant(e) = pred_counts.entry(a.p_ord) {
            let c = count_cursor
                .count_range_hint([a.p_ord as u64, 0, 0], [a.p_ord as u64, u64::MAX, u64::MAX])
                .map_err(ExprError::from_storage)?;
            if c == 0 {
                return Ok(WcojPlanOutcome::Empty);
            }
            e.insert(c);
        }
    }

    let mut levels: Vec<Vec<ParticipantSpec>> = Vec::with_capacity(num_vars);
    for d in 0..num_vars {
        let mut specs = Vec::new();
        for a in &resolved {
            let hint = *pred_counts.get(&a.p_ord).unwrap_or(&usize::MAX);
            match (a.s, a.o) {
                (AtomEndpoint::Var(sv), other_ep) if sv == d => match other_ep {
                    AtomEndpoint::Const(c) => specs.push(ParticipantSpec::PosSubjOfKnown {
                        p_ord: a.p_ord,
                        other: SideVal::Const(c),
                    }),
                    AtomEndpoint::Var(ov) if ov < d => {
                        specs.push(ParticipantSpec::PosSubjOfKnown {
                            p_ord: a.p_ord,
                            other: SideVal::Ancestor(ov),
                        })
                    }
                    AtomEndpoint::Var(_) => {
                        specs.push(ParticipantSpec::SpoProbeSubj {
                            p_ord: a.p_ord,
                            hint,
                        });
                    }
                },
                (other_ep, AtomEndpoint::Var(ov)) if ov == d => match other_ep {
                    AtomEndpoint::Const(c) => specs.push(ParticipantSpec::SpoObjOfKnown {
                        p_ord: a.p_ord,
                        other: SideVal::Const(c),
                    }),
                    AtomEndpoint::Var(sv) if sv < d => specs.push(ParticipantSpec::SpoObjOfKnown {
                        p_ord: a.p_ord,
                        other: SideVal::Ancestor(sv),
                    }),
                    AtomEndpoint::Var(_) => {
                        specs.push(ParticipantSpec::PosDistinctObj {
                            p_ord: a.p_ord,
                            hint,
                        });
                    }
                },
                _ => {}
            }
        }
        if specs.is_empty() {
            return Ok(WcojPlanOutcome::Fallback);
        }
        specs.sort_by_key(|s| s.priority_tier());
        levels.push(specs);
    }

    let driver_est_rows = match levels[0][0] {
        ParticipantSpec::PosDistinctObj { hint, .. }
        | ParticipantSpec::SpoProbeSubj { hint, .. } => hint,
        ParticipantSpec::PosSubjOfKnown { p_ord, .. }
        | ParticipantSpec::SpoObjOfKnown { p_ord, .. } => *pred_counts.get(&p_ord).unwrap_or(&0),
    };

    Ok(WcojPlanOutcome::Ready(SeekWcojBlueprint {
        g_id,
        num_vars,
        var_slots,
        levels,
        driver_est_rows,
    }))
}
