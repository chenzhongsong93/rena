//! SRL 1.2 紧凑整数求值内核 + Gauss-Seidel Semi-Naive + 原生图快照入口（Issue #152 `T-01..T-04`, `T-07`）

use rena_rdf::datetime::DateTime;
use rena_rdf::dict::is_dict_term_id;
use rena_rdf::dict::term_id_type;
use rena_rdf::encoded::TAG_NAMED_NODE;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Graph, ResolvedGraphId, ResolvedGraphPred, StorageError};
use std::collections::{BTreeSet, HashMap, HashSet};

use super::ast::{
    AggAssign, AggExpr, AnnPat, BodyBasicElt, BodyElt, Expr, GNode, GroupElt, Path, Pred,
    PredObjects, ReifierId, SrlRule, SrlRuleSet, TmplTriple, TriplePat, Verb, RDF_TYPE,
};
use super::depgraph::Stratum;
use super::eval::{
    call_fn, ebv, eval_expr_with, sparql_order_cmp, Ev, EvalCx, SrlFnEvaluator, SrlGraph,
    SrlRunStats, SrlTriple,
};
use super::id_graph::{
    CompiledRuleVars, IdBucket, IdTriple, SmallSlots, SrlId, SrlIdGraph, SrlTermInterner,
    UNBOUND_ID,
};
use super::proof::{
    expr_uses_ec_fn, format_group_guard, CompactDerivation, LazyFilterGuard, LazyNegGuard,
    SrlEvalWithProofsResult, SrlGuardCheck, SrlProofLimits, SrlProofNode, SrlProofStore,
};
use crate::engine::MaterializeLimits;
use crate::error::ReasonerError;

const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// 原生图快照评估选图范围（Issue #152 `T-03`）
#[derive(Debug, Clone, Copy)]
pub enum NativeSrlGraphScope<'a> {
    Default,
    Named(&'a NamedNode),
    UnionDefaultAndNamed(&'a [NamedNode]),
    NamedSet(&'a [NamedNode]),
}

/// 原生图快照评估选项
#[derive(Debug, Clone)]
pub struct SrlNativeEvalOptions<'a> {
    pub scope: NativeSrlGraphScope<'a>,
    pub pred_filter: Option<&'a BTreeSet<NamedNode>>,
    pub collect_proofs: bool,
    pub targets: &'a [SrlTriple],
}

/// 原生图快照求值结果：保留紧凑 `SrlIdGraph` + `SrlTermInterner` + `SrlProofStore` 供 HTTP 层直编 JSON
#[derive(Debug)]
pub struct SrlNativeEvalResult {
    pub base_triples: usize,
    pub derived_indices: Vec<u32>,
    pub graph: SrlIdGraph,
    pub interner: SrlTermInterner,
    pub proof_store: SrlProofStore,
    pub stats: SrlRunStats,
    pub proof_records: usize,
    pub proof_truncated: bool,
    pub pred_pruned: bool,
}

impl SrlNativeEvalResult {
    pub fn term_of(&mut self, id: SrlId, graph: &dyn Graph) -> Result<&Term, ReasonerError> {
        self.interner.resolve_term(id, Some(graph))
    }

    pub fn native_id_of(&self, id: SrlId) -> Option<u64> {
        self.interner.native_id(id)
    }

    pub fn id_triple(&self, fact_idx: u32) -> IdTriple {
        self.graph.triple(fact_idx)
    }

    pub fn id_graph(&self) -> &SrlIdGraph {
        &self.graph
    }

    pub fn proof_store(&self) -> &SrlProofStore {
        &self.proof_store
    }

    pub fn materialize_graph(&mut self, graph: &dyn Graph) -> Result<SrlGraph, ReasonerError> {
        self.graph
            .materialize_derived(&mut self.interner, Some(graph))
    }

    /// 检查给定 `SrlTriple` 在当前求值结果下是否派生或断言存在（支持被裁剪图下的原生图精确探针）
    pub fn check_target_status(
        &mut self,
        triple: &SrlTriple,
        graph: &dyn Graph,
        scope: &NativeSrlGraphScope<'_>,
    ) -> Result<(bool /*derived*/, bool /*asserted*/, Option<u32>), ReasonerError> {
        let s_opt = self.interner.try_lookup_term(&triple.0, Some(graph))?;
        let p_opt = self
            .interner
            .try_lookup_term(&Term::NamedNode(triple.1.clone()), Some(graph))?;
        let o_opt = self.interner.try_lookup_term(&triple.2, Some(graph))?;
        if let (Some(s), Some(p), Some(o)) = (s_opt, p_opt, o_opt) {
            let id_t = IdTriple { s, p, o };
            if let Some(fidx) = self.graph.fact_idx_if_alive(&id_t) {
                let is_derived = self.graph.is_derived_idx(fidx);
                let is_asserted = self.graph.is_ground_idx(fidx);
                return Ok((is_derived, is_asserted, Some(fidx)));
            }
        }
        if !self.pred_pruned {
            return Ok((false, false, None));
        }
        let is_asserted = probe_native_contains(graph, scope, triple)?;
        Ok((false, is_asserted, None))
    }

    pub fn build_proof_node(
        &mut self,
        triple: &SrlTriple,
        fact_idx: Option<u32>,
        asserted_hint: bool,
        graph: &dyn Graph,
        max_depth: usize,
    ) -> Result<SrlProofNode, ReasonerError> {
        if let Some(idx) = fact_idx {
            if self.graph.is_ground_idx(idx) && !self.proof_store.contains_fact(idx) {
                return Ok(SrlProofNode::Asserted {
                    triple: triple.clone(),
                });
            }
            return self.proof_store.build_proof_node_for_fact(
                idx,
                &self.graph,
                &mut self.interner,
                Some(graph),
                max_depth,
            );
        }
        if asserted_hint {
            Ok(SrlProofNode::Asserted {
                triple: triple.clone(),
            })
        } else {
            Ok(SrlProofNode::RecordMissing {
                triple: triple.clone(),
            })
        }
    }

    pub fn build_proof_by_fact_idx(
        &mut self,
        fact_idx: u32,
        graph: &dyn Graph,
        max_depth: usize,
    ) -> Result<SrlProofNode, ReasonerError> {
        self.proof_store.build_proof_node_for_fact(
            fact_idx,
            &self.graph,
            &mut self.interner,
            Some(graph),
            max_depth,
        )
    }
}

fn probe_native_contains(
    graph: &dyn Graph,
    scope: &NativeSrlGraphScope<'_>,
    t: &SrlTriple,
) -> Result<bool, ReasonerError> {
    match scope {
        NativeSrlGraphScope::Default => probe_single_graph_contains(graph, None, t),
        NativeSrlGraphScope::Named(gn) => probe_single_graph_contains(graph, Some(gn), t),
        NativeSrlGraphScope::UnionDefaultAndNamed(ngs) => {
            if probe_single_graph_contains(graph, None, t)? {
                return Ok(true);
            }
            for ng in *ngs {
                if probe_single_graph_contains(graph, Some(ng), t)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        NativeSrlGraphScope::NamedSet(ngs) => {
            for ng in *ngs {
                if probe_single_graph_contains(graph, Some(ng), t)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

#[inline]
fn check_scan_err(graph: &dyn Graph) -> Result<(), ReasonerError> {
    if let Some(e) = graph.take_scan_error() {
        return Err(ReasonerError::Storage(e.to_string()));
    }
    Ok(())
}

fn probe_single_graph_contains(
    graph: &dyn Graph,
    g: Option<&NamedNode>,
    t: &SrlTriple,
) -> Result<bool, ReasonerError> {
    if graph.supports_native_term_ids() {
        let gp = graph.resolve_graph_pred_ids(g, &t.1);
        check_scan_err(graph)?;
        let ResolvedGraphPred::Found(g_id, p_ord) = gp else {
            return Ok(false);
        };
        let s_res = graph.resolve_term_id(&t.0);
        check_scan_err(graph)?;
        let rena_storage::ResolvedTermId::Found(s_id) = s_res else {
            return Ok(false);
        };
        let o_res = graph.resolve_term_id(&t.2);
        check_scan_err(graph)?;
        let rena_storage::ResolvedTermId::Found(o_id) = o_res else {
            return Ok(false);
        };
        let hit = graph
            .contains_raw_ids(g_id, s_id, p_ord, o_id)
            .unwrap_or(false);
        check_scan_err(graph)?;
        return Ok(hit);
    }
    let found = match g {
        None => graph
            .quads(Some(&t.0), Some(&t.1), Some(&t.2))
            .next()
            .is_some(),
        Some(gn) => graph
            .quads_in_graph(gn, Some(&t.0), Some(&t.1), Some(&t.2))
            .next()
            .is_some(),
    };
    check_scan_err(graph)?;
    Ok(found)
}

// ============================================================================
// 编译后整数模式、守卫与头模板
// ============================================================================

#[derive(Clone, Debug)]
pub(crate) enum IdPatTerm {
    Var(u16),
    Const(SrlId),
    Tt(Box<IdPatTerm>, Box<IdPatTerm>, Box<IdPatTerm>),
}

impl IdPatTerm {
    fn collect_slots(&self, out: &mut Vec<u16>) {
        match self {
            IdPatTerm::Var(v) => {
                if !out.contains(v) {
                    out.push(*v);
                }
            }
            IdPatTerm::Const(_) => {}
            IdPatTerm::Tt(s, p, o) => {
                s.collect_slots(out);
                p.collect_slots(out);
                o.collect_slots(out);
            }
        }
    }

    fn is_bound(&self, bound: &[bool]) -> bool {
        match self {
            IdPatTerm::Const(_) => true,
            IdPatTerm::Var(v) => bound.get(*v as usize).copied().unwrap_or(false),
            IdPatTerm::Tt(s, p, o) => s.is_bound(bound) && p.is_bound(bound) && o.is_bound(bound),
        }
    }

    fn has_bound_hit(&self, bound: &[bool]) -> bool {
        match self {
            IdPatTerm::Const(_) => false,
            IdPatTerm::Var(v) => bound.get(*v as usize).copied().unwrap_or(false),
            IdPatTerm::Tt(s, p, o) => s.is_bound(bound) && p.is_bound(bound) && o.is_bound(bound),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct IdPatTriple {
    pub(crate) s: IdPatTerm,
    pub(crate) p: IdPatTerm,
    pub(crate) o: IdPatTerm,
    pub(crate) vars: Vec<u16>,
}

impl IdPatTriple {
    fn new(s: IdPatTerm, p: IdPatTerm, o: IdPatTerm) -> Self {
        let mut vars = Vec::new();
        s.collect_slots(&mut vars);
        p.collect_slots(&mut vars);
        o.collect_slots(&mut vars);
        Self { s, p, o, vars }
    }
}

#[derive(Clone, Debug)]
enum IdHeadTerm {
    Var(u16),
    Const(SrlId),
}

#[derive(Clone, Debug)]
enum IdHeadPlan {
    Fast {
        triples: Vec<(IdHeadTerm, IdHeadTerm, IdHeadTerm)>,
    },
    General {
        templates: Vec<TmplTriple>,
    },
}

#[derive(Clone, Debug)]
pub(super) enum IdSegment {
    Bgp(Vec<IdPatTriple>),
    Filter {
        expr_idx: u32,
        var_slots: Vec<u16>,
    },
    Not {
        ground_only: bool,
        body_idx: u32,
        var_slots: Vec<u16>,
        elts: Vec<IdNotElt>,
    },
    Assign {
        slot: u16,
        var_name: String,
        expr_idx: u32,
        var_slots: Vec<u16>,
    },
    Group {
        key_slots: Vec<u16>,
        key_names: Vec<String>,
        body: Vec<IdGroupElt>,
        aggs: Vec<(u16, AggAssign)>,
        guard_label_aggs: Vec<AggAssign>,
    },
}

#[derive(Clone, Debug)]
pub(super) enum IdNotElt {
    Bgp(Vec<IdPatTriple>),
    Filter(u32),
}

#[derive(Clone, Debug)]
pub(super) enum IdGroupElt {
    Bgp(Vec<IdPatTriple>),
    Filter {
        expr_idx: u32,
        var_slots: Vec<u16>,
    },
    Assign {
        slot: u16,
        var_name: String,
        expr_idx: u32,
        var_slots: Vec<u16>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledRulePlan {
    pub(crate) rule_index: usize,
    pub(crate) vars: CompiledRuleVars,
    pub(super) segments: Vec<IdSegment>,
    head: IdHeadPlan,
    pub(crate) body_ground_only: bool,
    pub(crate) pos_pred_ids: Vec<SrlId>,
    pub(crate) has_wildcard_pos_pred: bool,
    pub(crate) total_pos_pats: usize,
}

impl CompiledRulePlan {
    /// 收集整条规则体（含 `NOT` 与 `GROUP`）读取的谓词 ID 集及是否存在通配谓词 `?p`
    pub(super) fn body_pred_footprint(&self) -> (Vec<SrlId>, bool) {
        let mut preds = Vec::new();
        let mut has_wild = false;
        let mut collect_pats = |pats: &[IdPatTriple]| {
            for pat in pats {
                match pat.p {
                    IdPatTerm::Const(c) => {
                        if !preds.contains(&c) {
                            preds.push(c);
                        }
                    }
                    _ => has_wild = true,
                }
            }
        };
        for seg in &self.segments {
            match seg {
                IdSegment::Bgp(pats) => collect_pats(pats),
                IdSegment::Not { elts, .. } => {
                    for e in elts {
                        if let IdNotElt::Bgp(pats) = e {
                            collect_pats(pats);
                        }
                    }
                }
                IdSegment::Group { body, .. } => {
                    for g in body {
                        if let IdGroupElt::Bgp(pats) = g {
                            collect_pats(pats);
                        }
                    }
                }
                IdSegment::Filter { .. } | IdSegment::Assign { .. } => {}
            }
        }
        (preds, has_wild)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct IdSlotRow {
    pub(crate) slots: SmallSlots,
    pub(crate) positive_premises: Vec<u32>,
    pub(crate) negative_guards: Vec<LazyNegGuard>,
    pub(crate) filter_guards: Vec<LazyFilterGuard>,
}

impl IdSlotRow {
    pub(super) fn empty(num_vars: usize) -> Self {
        Self {
            slots: SmallSlots::with_len(num_vars),
            positive_premises: Vec::new(),
            negative_guards: Vec::new(),
            filter_guards: Vec::new(),
        }
    }
}

struct CompileCx<'a> {
    bnode_vars: HashMap<String, String>,
    fresh_var: usize,
    vars: &'a mut CompiledRuleVars,
    interner: &'a mut SrlTermInterner,
    graph: Option<&'a dyn Graph>,
    proof_store: &'a mut SrlProofStore,
}

impl CompileCx<'_> {
    fn fresh_var(&mut self) -> u16 {
        let name = format!("__srlf{}", self.fresh_var);
        self.fresh_var += 1;
        self.vars.intern_var(&name)
    }

    fn intern_iri(&mut self, nn: &NamedNode) -> Result<SrlId, ReasonerError> {
        self.interner
            .intern_term(&Term::NamedNode(nn.clone()), self.graph)
    }

    fn intern_const(&mut self, t: &Term) -> Result<SrlId, ReasonerError> {
        self.interner.intern_term(t, self.graph)
    }
}

fn collect_expr_var_slots(expr: &Expr, vars: &CompiledRuleVars) -> Vec<u16> {
    let mut names = Vec::new();
    expr.collect_vars(&mut names);
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        if let Some(s) = vars.get_slot(&n) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

fn collect_not_var_slots(body: &[BodyBasicElt], vars: &CompiledRuleVars) -> Vec<u16> {
    let mut names = Vec::new();
    for b in body {
        match b {
            BodyBasicElt::Triples(ts) => {
                for tp in ts {
                    tp.s.collect_vars(&mut names);
                    tp.pred.collect_vars(&mut names);
                    tp.o.collect_vars(&mut names);
                    for a in &tp.anns {
                        a.collect_vars(&mut names);
                    }
                }
            }
            BodyBasicElt::Filter(e) => e.collect_vars(&mut names),
        }
    }
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        if let Some(s) = vars.get_slot(&n) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

fn collect_body_bnode_labels_from_basic(elts: &[BodyBasicElt], out: &mut HashSet<String>) {
    for e in elts {
        if let BodyBasicElt::Triples(ts) = e {
            for t in ts {
                collect_gnode_bnodes(&t.s, out);
                collect_gnode_bnodes(&t.o, out);
                collect_ann_bnodes(&t.anns, out);
            }
        }
    }
}

fn collect_gnode_bnodes(n: &GNode, out: &mut HashSet<String>) {
    match n {
        GNode::BNode(l) => {
            out.insert(l.clone());
        }
        GNode::Collection(ms) => ms.iter().for_each(|m| collect_gnode_bnodes(m, out)),
        GNode::BNodePlist(pos) => {
            for po in pos {
                for (o, anns) in &po.objects {
                    collect_gnode_bnodes(o, out);
                    collect_ann_bnodes(anns, out);
                }
            }
        }
        GNode::TripleTerm(tt) => {
            collect_gnode_bnodes(&tt.s, out);
            collect_gnode_bnodes(&tt.o, out);
        }
        GNode::Reified(r) => {
            collect_gnode_bnodes(&r.s, out);
            collect_gnode_bnodes(&r.o, out);
            if let Some(ReifierId::BNode(l)) = &r.reifier {
                out.insert(l.clone());
            }
        }
        _ => {}
    }
}

fn collect_ann_bnodes(anns: &[AnnPat], out: &mut HashSet<String>) {
    for a in anns {
        match a {
            AnnPat::Reifier(Some(ReifierId::BNode(l))) => {
                out.insert(l.clone());
            }
            AnnPat::Reifier(_) => {}
            AnnPat::Block(pos) => {
                for po in pos {
                    for (o, sub) in &po.objects {
                        collect_gnode_bnodes(o, out);
                        collect_ann_bnodes(sub, out);
                    }
                }
            }
        }
    }
}

fn collect_rule_all_vars_and_bnodes(r: &SrlRule) -> (HashSet<String>, HashSet<String>) {
    let mut vars = HashSet::new();
    let mut bnodes = HashSet::new();
    let mut vvec = Vec::new();
    for tmpl in &r.head {
        tmpl.s.collect_vars(&mut vvec);
        tmpl.pred.collect_vars(&mut vvec);
        tmpl.o.collect_vars(&mut vvec);
        for a in &tmpl.anns {
            a.collect_vars(&mut vvec);
        }
    }
    for e in &r.body {
        match e {
            BodyElt::Triples(ts) => {
                for t in ts {
                    t.s.collect_vars(&mut vvec);
                    t.pred.collect_vars(&mut vvec);
                    t.o.collect_vars(&mut vvec);
                    for a in &t.anns {
                        a.collect_vars(&mut vvec);
                    }
                    collect_gnode_bnodes(&t.s, &mut bnodes);
                    collect_gnode_bnodes(&t.o, &mut bnodes);
                    collect_ann_bnodes(&t.anns, &mut bnodes);
                }
            }
            BodyElt::Filter(ex) => ex.collect_vars(&mut vvec),
            BodyElt::Assign { var, expr } => {
                vvec.push(var.clone());
                expr.collect_vars(&mut vvec);
            }
            BodyElt::Not { body, .. } => {
                collect_body_bnode_labels_from_basic(body, &mut bnodes);
                for b in body {
                    match b {
                        BodyBasicElt::Triples(ts) => {
                            for t in ts {
                                t.s.collect_vars(&mut vvec);
                                t.pred.collect_vars(&mut vvec);
                                t.o.collect_vars(&mut vvec);
                                for a in &t.anns {
                                    a.collect_vars(&mut vvec);
                                }
                            }
                        }
                        BodyBasicElt::Filter(ex) => ex.collect_vars(&mut vvec),
                    }
                }
            }
            BodyElt::Group { keys, body, aggs } => {
                vvec.extend(keys.iter().cloned());
                for g in body {
                    match g {
                        GroupElt::Triples(ts) => {
                            for t in ts {
                                t.s.collect_vars(&mut vvec);
                                t.pred.collect_vars(&mut vvec);
                                t.o.collect_vars(&mut vvec);
                                for a in &t.anns {
                                    a.collect_vars(&mut vvec);
                                }
                                collect_gnode_bnodes(&t.s, &mut bnodes);
                                collect_gnode_bnodes(&t.o, &mut bnodes);
                                collect_ann_bnodes(&t.anns, &mut bnodes);
                            }
                        }
                        GroupElt::Filter(ex) => ex.collect_vars(&mut vvec),
                        GroupElt::Assign { var, expr } => {
                            vvec.push(var.clone());
                            expr.collect_vars(&mut vvec);
                        }
                    }
                }
                for a in aggs {
                    vvec.push(a.var.clone());
                    match &a.agg {
                        AggExpr::Count { arg: Some(v), .. }
                        | AggExpr::Sum { var: v }
                        | AggExpr::Min { var: v }
                        | AggExpr::Max { var: v } => vvec.push(v.clone()),
                        AggExpr::Count { arg: None, .. } => {}
                    }
                }
            }
        }
    }
    vars.extend(vvec);
    (vars, bnodes)
}

fn compile_verb_pat(v: &Verb, cx: &mut CompileCx) -> Result<IdPatTerm, ReasonerError> {
    Ok(match v {
        Verb::Iri(i) => IdPatTerm::Const(cx.intern_iri(i)?),
        Verb::A => IdPatTerm::Const(cx.intern_iri(&NamedNode::new(RDF_TYPE))?),
        Verb::Var(x) => IdPatTerm::Var(cx.vars.intern_var(x)),
    })
}

fn compile_pred_pat(p: &Pred, cx: &mut CompileCx) -> Result<IdPatTerm, ReasonerError> {
    Ok(match p {
        Pred::Iri(i) => IdPatTerm::Const(cx.intern_iri(i)?),
        Pred::A => IdPatTerm::Const(cx.intern_iri(&NamedNode::new(RDF_TYPE))?),
        Pred::Var(v) => IdPatTerm::Var(cx.vars.intern_var(v)),
        Pred::Path(_) => unreachable!("Path handled by caller"),
    })
}

fn compile_reifier_pat(
    id: &Option<ReifierId>,
    cx: &mut CompileCx,
) -> Result<IdPatTerm, ReasonerError> {
    Ok(match id {
        None => IdPatTerm::Var(cx.fresh_var()),
        Some(ReifierId::Var(v)) => IdPatTerm::Var(cx.vars.intern_var(v)),
        Some(ReifierId::Iri(i)) => IdPatTerm::Const(cx.intern_iri(i)?),
        Some(ReifierId::BNode(l)) => {
            let v = cx
                .bnode_vars
                .get(l)
                .cloned()
                .ok_or_else(|| ReasonerError::SrlWellformed(format!("bnode _:{l} 未重命名")))?;
            IdPatTerm::Var(cx.vars.intern_var(&v))
        }
    })
}

fn compile_gnode_pat(
    n: &GNode,
    cx: &mut CompileCx,
) -> Result<(IdPatTerm, Vec<IdPatTriple>), ReasonerError> {
    Ok(match n {
        GNode::Var(v) => (IdPatTerm::Var(cx.vars.intern_var(v)), Vec::new()),
        GNode::Iri(i) => (IdPatTerm::Const(cx.intern_iri(i)?), Vec::new()),
        GNode::Literal(l) => (
            IdPatTerm::Const(cx.intern_const(&Term::Literal(l.clone()))?),
            Vec::new(),
        ),
        GNode::BNode(l) => {
            let v = cx.bnode_vars.get(l).cloned().ok_or_else(|| {
                ReasonerError::SrlWellformed(format!("体模式 bnode 标签 _:{l} 未重命名"))
            })?;
            (IdPatTerm::Var(cx.vars.intern_var(&v)), Vec::new())
        }
        GNode::Nil => (
            IdPatTerm::Const(cx.intern_iri(&NamedNode::new(RDF_NIL))?),
            Vec::new(),
        ),
        GNode::Collection(ms) => {
            let nil_id = cx.intern_iri(&NamedNode::new(RDF_NIL))?;
            if ms.is_empty() {
                (IdPatTerm::Const(nil_id), Vec::new())
            } else {
                let first_id = cx.intern_iri(&NamedNode::new(RDF_FIRST))?;
                let rest_id = cx.intern_iri(&NamedNode::new(RDF_REST))?;
                let cells: Vec<IdPatTerm> = (0..ms.len())
                    .map(|_| IdPatTerm::Var(cx.fresh_var()))
                    .collect();
                let mut out = Vec::new();
                for (i, m) in ms.iter().enumerate() {
                    let (mr, extra) = compile_gnode_pat(m, cx)?;
                    out.extend(extra);
                    out.push(IdPatTriple::new(
                        cells[i].clone(),
                        IdPatTerm::Const(first_id),
                        mr,
                    ));
                    out.push(IdPatTriple::new(
                        cells[i].clone(),
                        IdPatTerm::Const(rest_id),
                        if i + 1 == ms.len() {
                            IdPatTerm::Const(nil_id)
                        } else {
                            cells[i + 1].clone()
                        },
                    ));
                }
                (cells[0].clone(), out)
            }
        }
        GNode::BNodePlist(pos) => {
            let root = IdPatTerm::Var(cx.fresh_var());
            let out = compile_pred_objects(pos, &root, cx)?;
            (root, out)
        }
        GNode::TripleTerm(tt) => {
            let (s, mut out) = compile_gnode_pat(&tt.s, cx)?;
            let (o, extra) = compile_gnode_pat(&tt.o, cx)?;
            out.extend(extra);
            let p = compile_verb_pat(&tt.p, cx)?;
            (try_fold_ground_tt(s, p, o, cx)?, out)
        }
        GNode::Reified(r) => {
            let (s, mut out) = compile_gnode_pat(&r.s, cx)?;
            let (o, extra) = compile_gnode_pat(&r.o, cx)?;
            out.extend(extra);
            let p = compile_verb_pat(&r.pred, cx)?;
            let rid = compile_reifier_pat(&r.reifier, cx)?;
            let reifies_id = cx.intern_iri(&NamedNode::new(RDF_REIFIES))?;
            let tt = try_fold_ground_tt(s, p, o, cx)?;
            out.push(IdPatTriple::new(
                rid.clone(),
                IdPatTerm::Const(reifies_id),
                tt,
            ));
            (rid, out)
        }
    })
}

fn try_fold_ground_tt(
    s: IdPatTerm,
    p: IdPatTerm,
    o: IdPatTerm,
    cx: &mut CompileCx,
) -> Result<IdPatTerm, ReasonerError> {
    if let (IdPatTerm::Const(sid), IdPatTerm::Const(pid), IdPatTerm::Const(oid)) = (&s, &p, &o) {
        let id = cx.interner.intern_triple_term(*sid, *pid, *oid, cx.graph)?;
        return Ok(IdPatTerm::Const(id));
    }
    Ok(IdPatTerm::Tt(Box::new(s), Box::new(p), Box::new(o)))
}

fn compile_path_pat(
    s: IdPatTerm,
    path: &Path,
    o: IdPatTerm,
    cx: &mut CompileCx,
) -> Result<Vec<IdPatTriple>, ReasonerError> {
    Ok(match path {
        Path::Iri(i) => vec![IdPatTriple::new(s, IdPatTerm::Const(cx.intern_iri(i)?), o)],
        Path::A => vec![IdPatTriple::new(
            s,
            IdPatTerm::Const(cx.intern_iri(&NamedNode::new(RDF_TYPE))?),
            o,
        )],
        Path::Inverse(inner) => compile_path_pat(o, inner, s, cx)?,
        Path::Seq(ps) => {
            let mut mids = Vec::with_capacity(ps.len().saturating_sub(1));
            for _ in 0..ps.len().saturating_sub(1) {
                mids.push(IdPatTerm::Var(cx.fresh_var()));
            }
            let mut out = Vec::new();
            for (i, seg) in ps.iter().enumerate() {
                let seg_s = if i == 0 {
                    s.clone()
                } else {
                    mids[i - 1].clone()
                };
                let seg_o = if i + 1 == ps.len() {
                    o.clone()
                } else {
                    mids[i].clone()
                };
                out.extend(compile_path_pat(seg_s, seg, seg_o, cx)?);
            }
            out
        }
    })
}

fn compile_ann_pats(
    anns: &[AnnPat],
    s: &IdPatTerm,
    p: &IdPatTerm,
    o: &IdPatTerm,
    cx: &mut CompileCx,
) -> Result<Vec<IdPatTriple>, ReasonerError> {
    let mut out = Vec::new();
    let mut reifier: Option<IdPatTerm> = None;
    let reifies_id = if !anns.is_empty() {
        Some(cx.intern_iri(&NamedNode::new(RDF_REIFIES))?)
    } else {
        None
    };
    for a in anns {
        match a {
            AnnPat::Reifier(id) => {
                let r = compile_reifier_pat(id, cx)?;
                let tt = try_fold_ground_tt(s.clone(), p.clone(), o.clone(), cx)?;
                out.push(IdPatTriple::new(
                    r.clone(),
                    IdPatTerm::Const(reifies_id.unwrap()),
                    tt,
                ));
                reifier = Some(r);
            }
            AnnPat::Block(pos) => {
                let r = match &reifier {
                    Some(r) => r.clone(),
                    None => {
                        let r = IdPatTerm::Var(cx.fresh_var());
                        let tt = try_fold_ground_tt(s.clone(), p.clone(), o.clone(), cx)?;
                        out.push(IdPatTriple::new(
                            r.clone(),
                            IdPatTerm::Const(reifies_id.unwrap()),
                            tt,
                        ));
                        reifier = Some(r.clone());
                        r
                    }
                };
                out.extend(compile_pred_objects(pos, &r, cx)?);
            }
        }
    }
    Ok(out)
}

fn compile_pred_objects(
    pos: &[PredObjects],
    subj: &IdPatTerm,
    cx: &mut CompileCx,
) -> Result<Vec<IdPatTriple>, ReasonerError> {
    let mut out = Vec::new();
    for po in pos {
        for (on, anns) in &po.objects {
            let (o, extra) = compile_gnode_pat(on, cx)?;
            out.extend(extra);
            match &po.pred {
                Pred::Path(path) => {
                    if !anns.is_empty() {
                        return Err(ReasonerError::Unsupported(
                            "路径谓语属性表上的注解（fail-closed）".into(),
                        ));
                    }
                    out.extend(compile_path_pat(subj.clone(), path, o, cx)?);
                }
                p => {
                    let pt = compile_pred_pat(p, cx)?;
                    out.push(IdPatTriple::new(subj.clone(), pt.clone(), o.clone()));
                    out.extend(compile_ann_pats(anns, subj, &pt, &o, cx)?);
                }
            }
        }
    }
    Ok(out)
}

fn compile_triple_pat(
    t: &TriplePat,
    cx: &mut CompileCx,
) -> Result<Vec<IdPatTriple>, ReasonerError> {
    let (s, mut out) = compile_gnode_pat(&t.s, cx)?;
    let (o, extra) = compile_gnode_pat(&t.o, cx)?;
    out.extend(extra);
    match &t.pred {
        Pred::Path(path) => {
            if !t.anns.is_empty() {
                return Err(ReasonerError::Unsupported(
                    "路径谓语三元组模式上的注解（文法角，语义未定义——fail-closed）".into(),
                ));
            }
            out.extend(compile_path_pat(s, path, o, cx)?);
        }
        p => {
            let pt = compile_pred_pat(p, cx)?;
            out.push(IdPatTriple::new(s.clone(), pt.clone(), o.clone()));
            out.extend(compile_ann_pats(&t.anns, &s, &pt, &o, cx)?);
        }
    }
    Ok(out)
}

fn compile_head_plan(
    head: &[TmplTriple],
    vars: &mut CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<IdHeadPlan, ReasonerError> {
    let mut simple = Vec::with_capacity(head.len());
    for tt in head {
        if !tt.anns.is_empty() {
            return Ok(IdHeadPlan::General {
                templates: head.to_vec(),
            });
        }
        let s = match compile_simple_head_node(&tt.s, vars, interner, graph)? {
            Some(h) => h,
            None => {
                return Ok(IdHeadPlan::General {
                    templates: head.to_vec(),
                })
            }
        };
        let p = match &tt.pred {
            Pred::Iri(i) => {
                IdHeadTerm::Const(interner.intern_term(&Term::NamedNode(i.clone()), graph)?)
            }
            Pred::A => IdHeadTerm::Const(
                interner.intern_term(&Term::NamedNode(NamedNode::new(RDF_TYPE)), graph)?,
            ),
            Pred::Var(v) => IdHeadTerm::Var(vars.intern_var(v)),
            Pred::Path(_) => {
                return Err(ReasonerError::Unsupported(
                    "头模板路径谓语（fail-closed）".into(),
                ))
            }
        };
        let o = match compile_simple_head_node(&tt.o, vars, interner, graph)? {
            Some(h) => h,
            None => {
                return Ok(IdHeadPlan::General {
                    templates: head.to_vec(),
                })
            }
        };
        simple.push((s, p, o));
    }
    Ok(IdHeadPlan::Fast { triples: simple })
}

fn compile_simple_head_node(
    n: &GNode,
    vars: &mut CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<Option<IdHeadTerm>, ReasonerError> {
    Ok(match n {
        GNode::Var(v) => Some(IdHeadTerm::Var(vars.intern_var(v))),
        GNode::Iri(i) => Some(IdHeadTerm::Const(
            interner.intern_term(&Term::NamedNode(i.clone()), graph)?,
        )),
        GNode::Literal(l) => Some(IdHeadTerm::Const(
            interner.intern_term(&Term::Literal(l.clone()), graph)?,
        )),
        GNode::Nil => Some(IdHeadTerm::Const(
            interner.intern_term(&Term::NamedNode(NamedNode::new(RDF_NIL)), graph)?,
        )),
        GNode::Collection(ms) if ms.is_empty() => Some(IdHeadTerm::Const(
            interner.intern_term(&Term::NamedNode(NamedNode::new(RDF_NIL)), graph)?,
        )),
        _ => None,
    })
}

pub(crate) fn compile_rule_plan(
    rule_index: usize,
    r: &SrlRule,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    proof_store: &mut SrlProofStore,
) -> Result<CompiledRulePlan, ReasonerError> {
    let (all_vars, bnode_labels) = collect_rule_all_vars_and_bnodes(r);
    let mut bnode_vars = HashMap::new();
    for l in bnode_labels {
        let mut cand = format!("__srlb_{l}");
        while all_vars.contains(&cand) {
            cand = format!("_{cand}");
        }
        bnode_vars.insert(l, cand);
    }

    let mut vars = CompiledRuleVars::default();
    let mut segments = Vec::new();
    let mut cx = CompileCx {
        bnode_vars,
        fresh_var: 0,
        vars: &mut vars,
        interner,
        graph,
        proof_store,
    };

    let mut i = 0;
    while i < r.body.len() {
        match &r.body[i] {
            BodyElt::Triples(_) => {
                let mut pats = Vec::new();
                while i < r.body.len() {
                    if let BodyElt::Triples(ts) = &r.body[i] {
                        for t in ts {
                            pats.extend(compile_triple_pat(t, &mut cx)?);
                        }
                        i += 1;
                    } else {
                        break;
                    }
                }
                segments.push(IdSegment::Bgp(pats));
                continue;
            }
            BodyElt::Filter(f) => {
                let var_slots = collect_expr_var_slots(f, cx.vars);
                let expr_idx = cx.proof_store.register_expr(f.clone());
                segments.push(IdSegment::Filter {
                    expr_idx,
                    var_slots,
                });
            }
            BodyElt::Assign { var, expr } => {
                let slot = cx.vars.intern_var(var);
                let var_slots = collect_expr_var_slots(expr, cx.vars);
                let expr_idx = cx.proof_store.register_expr(expr.clone());
                segments.push(IdSegment::Assign {
                    slot,
                    var_name: var.clone(),
                    expr_idx,
                    var_slots,
                });
            }
            BodyElt::Not { ground_only, body } => {
                let var_slots = collect_not_var_slots(body, cx.vars);
                let body_idx = cx.proof_store.register_neg_body(body.clone());
                let mut elts = Vec::new();
                let mut bi = 0;
                while bi < body.len() {
                    match &body[bi] {
                        BodyBasicElt::Triples(_) => {
                            let mut pats = Vec::new();
                            while bi < body.len() {
                                if let BodyBasicElt::Triples(ts) = &body[bi] {
                                    for t in ts {
                                        pats.extend(compile_triple_pat(t, &mut cx)?);
                                    }
                                    bi += 1;
                                } else {
                                    break;
                                }
                            }
                            elts.push(IdNotElt::Bgp(pats));
                            continue;
                        }
                        BodyBasicElt::Filter(f) => {
                            let expr_idx = cx.proof_store.register_expr(f.clone());
                            elts.push(IdNotElt::Filter(expr_idx));
                        }
                    }
                    bi += 1;
                }
                segments.push(IdSegment::Not {
                    ground_only: *ground_only,
                    body_idx,
                    var_slots,
                    elts,
                });
            }
            BodyElt::Group { keys, body, aggs } => {
                let mut key_slots = Vec::with_capacity(keys.len());
                for k in keys {
                    key_slots.push(cx.vars.intern_var(k));
                }
                let mut gelts = Vec::new();
                let mut gi = 0;
                while gi < body.len() {
                    match &body[gi] {
                        GroupElt::Triples(_) => {
                            let mut pats = Vec::new();
                            while gi < body.len() {
                                if let GroupElt::Triples(ts) = &body[gi] {
                                    for t in ts {
                                        pats.extend(compile_triple_pat(t, &mut cx)?);
                                    }
                                    gi += 1;
                                } else {
                                    break;
                                }
                            }
                            gelts.push(IdGroupElt::Bgp(pats));
                            continue;
                        }
                        GroupElt::Filter(f) => {
                            let f_slots = collect_expr_var_slots(f, cx.vars);
                            let expr_idx = cx.proof_store.register_expr(f.clone());
                            gelts.push(IdGroupElt::Filter {
                                expr_idx,
                                var_slots: f_slots,
                            });
                        }
                        GroupElt::Assign { var, expr } => {
                            let slot = cx.vars.intern_var(var);
                            let f_slots = collect_expr_var_slots(expr, cx.vars);
                            let expr_idx = cx.proof_store.register_expr(expr.clone());
                            gelts.push(IdGroupElt::Assign {
                                slot,
                                var_name: var.clone(),
                                expr_idx,
                                var_slots: f_slots,
                            });
                        }
                    }
                    gi += 1;
                }
                let mut agg_slots = Vec::with_capacity(aggs.len());
                for a in aggs {
                    let out_slot = cx.vars.intern_var(&a.var);
                    match &a.agg {
                        AggExpr::Count { arg: Some(v), .. }
                        | AggExpr::Sum { var: v }
                        | AggExpr::Min { var: v }
                        | AggExpr::Max { var: v } => {
                            cx.vars.intern_var(v);
                        }
                        AggExpr::Count { arg: None, .. } => {}
                    }
                    agg_slots.push((out_slot, a.clone()));
                }
                segments.push(IdSegment::Group {
                    key_slots,
                    key_names: keys.clone(),
                    body: gelts,
                    aggs: agg_slots,
                    guard_label_aggs: aggs.clone(),
                });
            }
        }
        i += 1;
    }

    let head = compile_head_plan(&r.head, &mut vars, interner, graph)?;
    let mut pos_pred_ids = Vec::new();
    let mut has_wildcard_pos_pred = false;
    let mut total_pos_pats = 0usize;
    for seg in &segments {
        if let IdSegment::Bgp(pats) = seg {
            total_pos_pats += pats.len();
            for pat in pats {
                match pat.p {
                    IdPatTerm::Const(pid) => {
                        if !pos_pred_ids.contains(&pid) {
                            pos_pred_ids.push(pid);
                        }
                    }
                    _ => has_wildcard_pos_pred = true,
                }
            }
        }
    }
    let var_names: Vec<String> = (0..vars.num_vars())
        .map(|idx| vars.name(idx as u16).to_string())
        .collect();
    if proof_store.rule_var_names.len() <= rule_index {
        proof_store
            .rule_var_names
            .resize_with(rule_index + 1, Vec::new);
    }
    proof_store.rule_var_names[rule_index] = var_names;

    Ok(CompiledRulePlan {
        rule_index,
        vars,
        segments,
        head,
        body_ground_only: r.body_ground_only,
        pos_pred_ids,
        has_wildcard_pos_pred,
        total_pos_pats,
    })
}

// ============================================================================
// 整数模式匹配与连接核心
// ============================================================================

fn resolve_id_pat(
    pat: &IdPatTerm,
    slots: &SmallSlots,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<Option<SrlId>, ReasonerError> {
    match pat {
        IdPatTerm::Const(id) => Ok(Some(*id)),
        IdPatTerm::Var(slot) => {
            let v = slots.get(*slot);
            Ok((v != UNBOUND_ID).then_some(v))
        }
        IdPatTerm::Tt(ps, pp, po) => {
            let (Some(s), Some(p), Some(o)) = (
                resolve_id_pat(ps, slots, interner, graph)?,
                resolve_id_pat(pp, slots, interner, graph)?,
                resolve_id_pat(po, slots, interner, graph)?,
            ) else {
                return Ok(None);
            };
            Ok(Some(interner.intern_triple_term(s, p, o, graph)?))
        }
    }
}

fn match_id_pat(
    pat: &IdPatTerm,
    val: SrlId,
    slots: &SmallSlots,
    delta: &mut Vec<(u16, SrlId)>,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<bool, ReasonerError> {
    match pat {
        IdPatTerm::Const(c) => Ok(*c == val),
        IdPatTerm::Var(slot) => {
            let cur = slots.get(*slot);
            if cur != UNBOUND_ID {
                return Ok(cur == val);
            }
            for &(ds, dv) in delta.iter() {
                if ds == *slot {
                    return Ok(dv == val);
                }
            }
            delta.push((*slot, val));
            Ok(true)
        }
        IdPatTerm::Tt(ps, pp, po) => {
            if !interner.is_possible_triple_term(val) {
                return Ok(false);
            }
            let term = interner.clone_term(val, graph)?;
            let Term::Triple(tt) = term else {
                return Ok(false);
            };
            let s_id = interner.intern_term(tt.s(), graph)?;
            let p_id = interner.intern_term(&Term::NamedNode(tt.p.clone()), graph)?;
            let o_id = interner.intern_term(tt.o(), graph)?;
            Ok(match_id_pat(ps, s_id, slots, delta, interner, graph)?
                && match_id_pat(pp, p_id, slots, delta, interner, graph)?
                && match_id_pat(po, o_id, slots, delta, interner, graph)?)
        }
    }
}

#[inline]
fn extend_row(
    base: &IdSlotRow,
    delta: &[(u16, SrlId)],
    premise_idx: u32,
    record_premises: bool,
) -> IdSlotRow {
    let mut next = base.clone();
    for &(slot, val) in delta {
        next.slots.set(slot, val);
    }
    if record_premises {
        next.positive_premises.push(premise_idx);
    }
    next
}

fn order_id_bgp(
    pats: &[IdPatTriple],
    bound: &[bool],
    g: &SrlIdGraph,
    forced_first: Option<usize>,
) -> Vec<(usize, bool)> {
    let mut remaining: Vec<(usize, usize)> = pats
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let s = match p.s {
                IdPatTerm::Const(c) => Some(c),
                _ => None,
            };
            let pv = match p.p {
                IdPatTerm::Const(c) => Some(c),
                _ => None,
            };
            let o = match p.o {
                IdPatTerm::Const(c) => Some(c),
                _ => None,
            };
            (i, g.estimate_bucket(s, pv, o))
        })
        .collect();

    if forced_first.is_none() && remaining.iter().any(|&(_, est)| est == 0) {
        return Vec::new();
    }

    let mut cur_bound = bound.to_vec();
    let mut ordered = Vec::with_capacity(remaining.len());

    if let Some(ff) = forced_first {
        if let Some(pos) = remaining.iter().position(|&(idx, _)| idx == ff) {
            let (orig_idx, _) = remaining.remove(pos);
            for &v in &pats[orig_idx].vars {
                cur_bound[v as usize] = true;
            }
            ordered.push((orig_idx, true));
        }
    }

    while !remaining.is_empty() {
        let best_pos = (0..remaining.len())
            .min_by_key(|&pos| {
                let (orig_idx, static_est) = remaining[pos];
                let pat = &pats[orig_idx];
                let shared = pat
                    .vars
                    .iter()
                    .filter(|&&v| cur_bound.get(v as usize).copied().unwrap_or(false))
                    .count();
                let unbound = pat.vars.len() - shared;
                let disconnected = cur_bound.iter().any(|&b| b) && shared == 0 && static_est > 1;
                let s_bound = pat.s.is_bound(&cur_bound);
                let o_bound = pat.o.is_bound(&cur_bound);
                let index_rank: u8 = match (s_bound, o_bound) {
                    (true, true) => 0,
                    (true, false) | (false, true) => 1,
                    (false, false) => 2,
                };
                (
                    disconnected,
                    unbound > 0,
                    static_est,
                    index_rank,
                    unbound,
                    orig_idx,
                )
            })
            .expect("non-empty remaining");
        let (orig_idx, _) = remaining.remove(best_pos);
        for &v in &pats[orig_idx].vars {
            cur_bound[v as usize] = true;
        }
        ordered.push((orig_idx, false));
    }
    ordered
}

#[allow(clippy::too_many_arguments)]
fn eval_id_pat_pushdown(
    g: &SrlIdGraph,
    pat: &IdPatTriple,
    seq: &[IdSlotRow],
    ground_only: bool,
    record_premises: bool,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    delta_override: Option<&[u32]>,
) -> Result<Vec<IdSlotRow>, ReasonerError> {
    let mut out = Vec::with_capacity(seq.len());
    let mut delta = Vec::with_capacity(3);
    for mu in seq {
        let s = resolve_id_pat(&pat.s, &mu.slots, interner, graph)?;
        let p = resolve_id_pat(&pat.p, &mu.slots, interner, graph)?;
        let o = resolve_id_pat(&pat.o, &mu.slots, interner, graph)?;

        let mut try_idx = |fact_idx: u32| -> Result<(), ReasonerError> {
            if !g.matches_view(fact_idx, ground_only) {
                return Ok(());
            }
            let t = g.triple(fact_idx);
            if let Some(sv) = s {
                if t.s != sv {
                    return Ok(());
                }
            }
            if let Some(pv) = p {
                if t.p != pv {
                    return Ok(());
                }
            }
            if let Some(ov) = o {
                if t.o != ov {
                    return Ok(());
                }
            }
            delta.clear();
            let matched = match_id_pat(&pat.s, t.s, &mu.slots, &mut delta, interner, graph)?
                && match_id_pat(&pat.p, t.p, &mu.slots, &mut delta, interner, graph)?
                && match_id_pat(&pat.o, t.o, &mu.slots, &mut delta, interner, graph)?;
            if matched {
                out.push(extend_row(mu, &delta, fact_idx, record_premises));
            }
            Ok(())
        };

        if let Some(d_idxs) = delta_override {
            for &fact_idx in d_idxs {
                try_idx(fact_idx)?;
            }
            continue;
        }

        match g.lookup_bucket(s, p, o, ground_only) {
            IdBucket::Empty => {}
            IdBucket::Single(idx) => try_idx(idx)?,
            IdBucket::Indices(idxs) => {
                for &idx in idxs {
                    try_idx(idx)?;
                }
            }
            IdBucket::All => {
                for idx in 0..g.total_slots() as u32 {
                    try_idx(idx)?;
                }
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn eval_id_pat_hash_join(
    g: &SrlIdGraph,
    pat: &IdPatTriple,
    seq: &[IdSlotRow],
    bound: &[bool],
    ground_only: bool,
    record_premises: bool,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<Vec<IdSlotRow>, ReasonerError> {
    let join_slots: Vec<u16> = pat
        .vars
        .iter()
        .copied()
        .filter(|&v| bound.get(v as usize).copied().unwrap_or(false))
        .collect();
    if join_slots.is_empty() {
        return eval_id_pat_pushdown(
            g,
            pat,
            seq,
            ground_only,
            record_premises,
            interner,
            graph,
            None,
        );
    }

    let empty_slots = SmallSlots::with_len(bound.len());
    let s = resolve_id_pat(&pat.s, &empty_slots, interner, graph)?;
    let p = resolve_id_pat(&pat.p, &empty_slots, interner, graph)?;
    let o = resolve_id_pat(&pat.o, &empty_slots, interner, graph)?;

    let mut groups: HashMap<Vec<SrlId>, Vec<usize>> = HashMap::new();
    for (idx, row) in seq.iter().enumerate() {
        let key: Vec<SrlId> = join_slots.iter().map(|&vs| row.slots.get(vs)).collect();
        groups.entry(key).or_default().push(idx);
    }

    let mut out = Vec::with_capacity(seq.len());
    let mut delta = Vec::with_capacity(3);
    let mut key_buf = Vec::with_capacity(join_slots.len());

    let mut on_fact = |fact_idx: u32| -> Result<(), ReasonerError> {
        if !g.matches_view(fact_idx, ground_only) {
            return Ok(());
        }
        let t = g.triple(fact_idx);
        delta.clear();
        let matched = match_id_pat(&pat.s, t.s, &empty_slots, &mut delta, interner, graph)?
            && match_id_pat(&pat.p, t.p, &empty_slots, &mut delta, interner, graph)?
            && match_id_pat(&pat.o, t.o, &empty_slots, &mut delta, interner, graph)?;
        if !matched {
            return Ok(());
        }
        key_buf.clear();
        for &ks in &join_slots {
            let kv = delta
                .iter()
                .find_map(|&(ds, dv)| (ds == ks).then_some(dv))
                .unwrap_or(UNBOUND_ID);
            if kv == UNBOUND_ID {
                return Ok(());
            }
            key_buf.push(kv);
        }
        if let Some(matches) = groups.get(&key_buf) {
            for &row_i in matches {
                out.push(extend_row(&seq[row_i], &delta, fact_idx, record_premises));
            }
        }
        Ok(())
    };

    match g.lookup_bucket(s, p, o, ground_only) {
        IdBucket::Empty => {}
        IdBucket::Single(idx) => on_fact(idx)?,
        IdBucket::Indices(idxs) => {
            for &idx in idxs {
                on_fact(idx)?;
            }
        }
        IdBucket::All => {
            for idx in 0..g.total_slots() as u32 {
                on_fact(idx)?;
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn eval_id_bgp(
    pats: &[IdPatTriple],
    mut seq: Vec<IdSlotRow>,
    g: &mut SrlIdGraph,
    num_vars: usize,
    ground_only: bool,
    record_premises: bool,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    delta_for_pat: Option<(usize, &[u32])>,
) -> Result<Vec<IdSlotRow>, ReasonerError> {
    if pats.is_empty() || seq.is_empty() {
        return Ok(seq);
    }
    for pat in pats {
        if matches!(pat.p, IdPatTerm::Var(_)) {
            let s = match pat.s {
                IdPatTerm::Const(c) => Some(c),
                _ => None,
            };
            let o = match pat.o {
                IdPatTerm::Const(c) => Some(c),
                _ => None,
            };
            g.prepare_for_wildcard_pred(s, o);
        }
    }
    let mut bound = SmallSlots::common_bound_slots(
        &seq.iter().map(|r| r.slots.clone()).collect::<Vec<_>>(),
        num_vars,
    );
    let ordered = order_id_bgp(pats, &bound, g, delta_for_pat.map(|(i, _)| i));
    if ordered.is_empty() {
        return Ok(Vec::new());
    }
    for (orig_idx, use_delta) in ordered {
        if seq.is_empty() {
            return Ok(Vec::new());
        }
        let pat = &pats[orig_idx];
        if use_delta {
            let d_idxs = delta_for_pat.unwrap().1;
            seq = eval_id_pat_pushdown(
                g,
                pat,
                &seq,
                ground_only,
                record_premises,
                interner,
                graph,
                Some(d_idxs),
            )?;
        } else {
            let est = {
                let empty = SmallSlots::with_len(num_vars);
                let s = resolve_id_pat(&pat.s, &empty, interner, graph)?;
                let p = resolve_id_pat(&pat.p, &empty, interner, graph)?;
                let o = resolve_id_pat(&pat.o, &empty, interner, graph)?;
                g.estimate_bucket(s, p, o)
            };
            if est == 0 {
                return Ok(Vec::new());
            }
            let top_useful = pat.s.has_bound_hit(&bound)
                || pat.o.has_bound_hit(&bound)
                || matches!(pat.p, IdPatTerm::Var(vp) if bound.get(vp as usize).copied().unwrap_or(false) && (pat.s.is_bound(&bound) || pat.o.is_bound(&bound)));
            let can_pushdown = top_useful && !(seq.len() > 8 && est.saturating_mul(4) < seq.len());
            seq = if can_pushdown {
                eval_id_pat_pushdown(
                    g,
                    pat,
                    &seq,
                    ground_only,
                    record_premises,
                    interner,
                    graph,
                    None,
                )?
            } else {
                eval_id_pat_hash_join(
                    g,
                    pat,
                    &seq,
                    &bound,
                    ground_only,
                    record_premises,
                    interner,
                    graph,
                )?
            };
        }
        for &v in &pat.vars {
            bound[v as usize] = true;
        }
    }
    Ok(seq)
}

fn eval_id_expr(
    expr: &Expr,
    slots: &SmallSlots,
    vars: &CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    cx: &mut EvalCx,
) -> Result<Ev, ReasonerError> {
    eval_expr_with(
        expr,
        &mut |name| {
            let Some(slot) = vars.get_slot(name) else {
                return Ok(None);
            };
            let tid = slots.get(slot);
            if tid == UNBOUND_ID {
                return Ok(None);
            }
            Ok(Some(interner.clone_term(tid, graph)?))
        },
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_id_not(
    elts: &[IdNotElt],
    seq: Vec<IdSlotRow>,
    g: &mut SrlIdGraph,
    ground_only: bool,
    vars: &CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    proof_store: &SrlProofStore,
    cx: &mut EvalCx,
) -> Result<bool, ReasonerError> {
    let mut cur = seq;
    for elt in elts {
        if cur.is_empty() {
            return Ok(true);
        }
        match elt {
            IdNotElt::Bgp(pats) => {
                cur = eval_id_bgp(
                    pats,
                    cur,
                    g,
                    vars.num_vars(),
                    ground_only,
                    false,
                    interner,
                    graph,
                    None,
                )?;
            }
            IdNotElt::Filter(expr_idx) => {
                let expr = &proof_store.filter_exprs[*expr_idx as usize];
                let mut keep = Vec::new();
                for mu in cur {
                    match eval_id_expr(expr, &mu.slots, vars, interner, graph, cx)? {
                        Ev::V(x) if ebv(&x) == Some(true) => keep.push(mu),
                        _ => {}
                    }
                }
                cur = keep;
            }
        }
    }
    Ok(cur.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn eval_id_group(
    key_slots: &[u16],
    key_names: &[String],
    body: &[IdGroupElt],
    aggs: &[(u16, AggAssign)],
    guard_label_aggs: &[AggAssign],
    seq: Vec<IdSlotRow>,
    g: &mut SrlIdGraph,
    ground_only: bool,
    rule_idx: usize,
    vars: &CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    proof_store: &SrlProofStore,
    cx: &mut EvalCx,
    record_proofs: bool,
) -> Result<Vec<IdSlotRow>, ReasonerError> {
    let mut out = Vec::new();
    for mu in seq {
        let mut mu_k = IdSlotRow::empty(vars.num_vars());
        mu_k.slots = mu.slots.retained_keys(vars, key_slots);
        let mut inner = vec![mu_k];
        for ge in body {
            match ge {
                IdGroupElt::Bgp(pats) => {
                    inner = eval_id_bgp(
                        pats,
                        inner,
                        g,
                        vars.num_vars(),
                        ground_only,
                        record_proofs,
                        interner,
                        graph,
                        None,
                    )?;
                }
                IdGroupElt::Filter {
                    expr_idx,
                    var_slots,
                } => {
                    let expr = &proof_store.filter_exprs[*expr_idx as usize];
                    let is_ec = expr_uses_ec_fn(expr);
                    let mut keep = Vec::new();
                    for mut r in inner {
                        match eval_id_expr(expr, &r.slots, vars, interner, graph, cx)? {
                            Ev::V(x) if ebv(&x) == Some(true) => {
                                if record_proofs {
                                    r.filter_guards.push(LazyFilterGuard::Deferred {
                                        is_ec,
                                        expr_idx: *expr_idx,
                                        rule_idx: rule_idx as u16,
                                        assign_var: None,
                                        var_vals: r.slots.retain_subset(var_slots),
                                        satisfied: true,
                                    });
                                }
                                keep.push(r);
                            }
                            _ => {}
                        }
                    }
                    inner = keep;
                }
                IdGroupElt::Assign {
                    slot,
                    var_name,
                    expr_idx,
                    var_slots,
                } => {
                    let expr = &proof_store.filter_exprs[*expr_idx as usize];
                    let is_ec = expr_uses_ec_fn(expr);
                    let mut keep = Vec::new();
                    for mut r in inner {
                        match eval_id_expr(expr, &r.slots, vars, interner, graph, cx)? {
                            Ev::V(x) => {
                                if record_proofs && is_ec {
                                    r.filter_guards.push(LazyFilterGuard::Deferred {
                                        is_ec: true,
                                        expr_idx: *expr_idx,
                                        rule_idx: rule_idx as u16,
                                        assign_var: Some(var_name.clone()),
                                        var_vals: r.slots.retain_subset(var_slots),
                                        satisfied: ebv(&x).unwrap_or(false),
                                    });
                                }
                                let tid = interner.intern_term(&x, graph)?;
                                r.slots.set(*slot, tid);
                                keep.push(r);
                            }
                            Ev::Err => {}
                        }
                    }
                    inner = keep;
                }
            }
        }

        let mut groups: Vec<(Vec<SrlId>, Vec<usize>)> = Vec::new();
        let mut idx_map: HashMap<Vec<SrlId>, usize> = HashMap::new();
        for (si, srow) in inner.iter().enumerate() {
            let gkey: Vec<SrlId> = key_slots.iter().map(|&ks| srow.slots.get(ks)).collect();
            if let Some(&idx) = idx_map.get(&gkey) {
                groups[idx].1.push(si);
            } else {
                idx_map.insert(gkey.clone(), groups.len());
                groups.push((gkey, vec![si]));
            }
        }
        if groups.is_empty() && key_slots.is_empty() {
            groups.push((Vec::new(), Vec::new()));
        }

        for (gkey, indices) in groups {
            let mut agg_vals = Vec::with_capacity(aggs.len());
            let mut ok = true;
            for (out_slot, a) in aggs {
                let val_opt = eval_id_agg(&a.agg, &inner, &indices, vars, interner, graph, cx)?;
                match val_opt {
                    Some(v) => agg_vals.push((*out_slot, interner.intern_term(&v, graph)?)),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let mut m2 = mu.clone();
            for (&ks, kv) in key_slots.iter().zip(gkey) {
                if kv != UNBOUND_ID {
                    m2.slots.set(ks, kv);
                }
            }
            for (os, ov) in agg_vals {
                m2.slots.set(os, ov);
            }
            if record_proofs {
                for &si in &indices {
                    for &p in &inner[si].positive_premises {
                        if !m2.positive_premises.contains(&p) {
                            m2.positive_premises.push(p);
                        }
                    }
                    for fg in &inner[si].filter_guards {
                        if !m2.filter_guards.contains(fg) {
                            m2.filter_guards.push(fg.clone());
                        }
                    }
                }
                let sol = vars.to_solution(&m2.slots, interner, graph)?;
                m2.filter_guards
                    .push(LazyFilterGuard::Preformatted(SrlGuardCheck {
                        kind: "group".to_string(),
                        expression: format_group_guard(key_names, guard_label_aggs, &sol),
                        satisfied: true,
                    }));
            }
            out.push(m2);
        }
    }
    Ok(out)
}

fn eval_id_agg(
    agg: &AggExpr,
    inner: &[IdSlotRow],
    indices: &[usize],
    vars: &CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    cx: &mut EvalCx,
) -> Result<Option<Term>, ReasonerError> {
    match agg {
        AggExpr::Count { distinct, arg } => {
            let count = match (distinct, arg) {
                (false, None) => indices.len() as u64,
                (true, None) => {
                    let mut seen = HashSet::new();
                    for &idx in indices {
                        let key = inner[idx].slots.collect_assigned_all(vars);
                        seen.insert(key);
                    }
                    seen.len() as u64
                }
                (false, Some(v)) => {
                    let slot = vars.get_slot(v);
                    indices
                        .iter()
                        .filter(|&&idx| slot.is_some_and(|s| inner[idx].slots.get(s) != UNBOUND_ID))
                        .count() as u64
                }
                (true, Some(v)) => {
                    let mut seen = HashSet::new();
                    if let Some(s) = vars.get_slot(v) {
                        for &idx in indices {
                            let val = inner[idx].slots.get(s);
                            if val != UNBOUND_ID {
                                seen.insert(val);
                            }
                        }
                    }
                    seen.len() as u64
                }
            };
            Ok(Some(Term::Literal(Literal {
                lexical: count.to_string(),
                datatype: Some(NamedNode::new(XSD_INTEGER)),
                lang: None,
                dir: None,
            })))
        }
        AggExpr::Sum { var } => {
            let Some(slot) = vars.get_slot(var) else {
                return Ok(Some(Term::Literal(Literal {
                    lexical: "0".to_string(),
                    datatype: Some(NamedNode::new(XSD_INTEGER)),
                    lang: None,
                    dir: None,
                })));
            };
            let mut vals = Vec::new();
            for &idx in indices {
                let tid = inner[idx].slots.get(slot);
                if tid != UNBOUND_ID {
                    vals.push(interner.clone_term(tid, graph)?);
                }
            }
            if vals.is_empty() {
                return Ok(Some(Term::Literal(Literal {
                    lexical: "0".to_string(),
                    datatype: Some(NamedNode::new(XSD_INTEGER)),
                    lang: None,
                    dir: None,
                })));
            }
            let mut acc = match call_fn(cx, "unary-plus", vec![Some(vals[0].clone())])? {
                Ev::V(t) => t,
                Ev::Err => return Ok(None),
            };
            for v in &vals[1..] {
                acc = match call_fn(cx, "plus", vec![Some(acc), Some(v.clone())])? {
                    Ev::V(t) => t,
                    Ev::Err => return Ok(None),
                };
            }
            Ok(Some(acc))
        }
        AggExpr::Min { var } | AggExpr::Max { var } => {
            let is_max = matches!(agg, AggExpr::Max { .. });
            let Some(slot) = vars.get_slot(var) else {
                return Ok(None);
            };
            let mut best: Option<Term> = None;
            for &idx in indices {
                let tid = inner[idx].slots.get(slot);
                if tid == UNBOUND_ID {
                    continue;
                }
                let t = interner.clone_term(tid, graph)?;
                best = Some(match best {
                    None => t,
                    Some(cur) => {
                        let ord = sparql_order_cmp(&t, &cur);
                        if (is_max && ord == std::cmp::Ordering::Greater)
                            || (!is_max && ord == std::cmp::Ordering::Less)
                        {
                            t
                        } else {
                            cur
                        }
                    }
                });
            }
            Ok(best)
        }
    }
}

pub(super) fn compile_head_patterns(
    rule: &SrlRule,
    vars: &mut CompiledRuleVars,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    proof_store: &mut SrlProofStore,
) -> Result<Vec<IdPatTriple>, ReasonerError> {
    let mut cx = CompileCx {
        bnode_vars: HashMap::new(),
        fresh_var: 0,
        vars,
        interner,
        graph,
        proof_store,
    };
    let mut out = Vec::with_capacity(rule.head.len());
    for tmpl in &rule.head {
        let tp = TriplePat {
            s: tmpl.s.clone(),
            pred: tmpl.pred.clone(),
            o: tmpl.o.clone(),
            anns: tmpl.anns.clone(),
        };
        out.extend(compile_triple_pat(&tp, &mut cx)?);
    }
    Ok(out)
}

pub(super) fn unify_id_triple(
    pat: &IdPatTriple,
    cand: IdTriple,
    num_vars: usize,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<Option<IdSlotRow>, ReasonerError> {
    let mut seed = IdSlotRow::empty(num_vars);
    let mut delta = Vec::with_capacity(4);
    let ok = match_id_pat(&pat.s, cand.s, &seed.slots, &mut delta, interner, graph)?
        && match_id_pat(&pat.p, cand.p, &seed.slots, &mut delta, interner, graph)?
        && match_id_pat(&pat.o, cand.o, &seed.slots, &mut delta, interner, graph)?;
    if !ok {
        return Ok(None);
    }
    seed.slots.ensure_len(num_vars);
    for (slot, val) in delta {
        seed.slots.set(slot, val);
    }
    Ok(Some(seed))
}

#[allow(clippy::too_many_arguments)]
fn eval_rule_with_plan(
    plan: &CompiledRulePlan,
    g: &mut SrlIdGraph,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    proof_store: &SrlProofStore,
    cx: &mut EvalCx,
    record_proofs: bool,
    delta_for_pat: Option<(usize, &[u32])>,
) -> Result<Vec<(IdTriple, Option<IdSlotRow>)>, ReasonerError> {
    eval_rule_from_seed(
        plan,
        IdSlotRow::empty(plan.vars.num_vars()),
        g,
        interner,
        graph,
        proof_store,
        cx,
        record_proofs,
        delta_for_pat,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_rule_from_seed(
    plan: &CompiledRulePlan,
    seed: IdSlotRow,
    g: &mut SrlIdGraph,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    proof_store: &SrlProofStore,
    cx: &mut EvalCx,
    record_proofs: bool,
    delta_for_pat: Option<(usize, &[u32])>,
) -> Result<Vec<(IdTriple, Option<IdSlotRow>)>, ReasonerError> {
    let mut seq = vec![seed];
    let mut pos_pat_cursor = 0usize;

    for seg in &plan.segments {
        if seq.is_empty() {
            return Ok(Vec::new());
        }
        match seg {
            IdSegment::Bgp(pats) => {
                let seg_end = pos_pat_cursor + pats.len();
                let local_delta = delta_for_pat.and_then(|(global_idx, slice)| {
                    if global_idx >= pos_pat_cursor && global_idx < seg_end {
                        Some((global_idx - pos_pat_cursor, slice))
                    } else {
                        None
                    }
                });
                seq = eval_id_bgp(
                    pats,
                    seq,
                    g,
                    plan.vars.num_vars(),
                    plan.body_ground_only,
                    record_proofs,
                    interner,
                    graph,
                    local_delta,
                )?;
                pos_pat_cursor = seg_end;
            }
            IdSegment::Filter {
                expr_idx,
                var_slots,
            } => {
                let expr = &proof_store.filter_exprs[*expr_idx as usize];
                let is_ec = expr_uses_ec_fn(expr);
                let mut keep = Vec::new();
                for mut mu in seq {
                    match eval_id_expr(expr, &mu.slots, &plan.vars, interner, graph, cx)? {
                        Ev::V(x) if ebv(&x) == Some(true) => {
                            if record_proofs {
                                mu.filter_guards.push(LazyFilterGuard::Deferred {
                                    is_ec,
                                    expr_idx: *expr_idx,
                                    rule_idx: plan.rule_index as u16,
                                    assign_var: None,
                                    var_vals: mu.slots.retain_subset(var_slots),
                                    satisfied: true,
                                });
                            }
                            keep.push(mu);
                        }
                        _ => {}
                    }
                }
                seq = keep;
            }
            IdSegment::Assign {
                slot,
                var_name,
                expr_idx,
                var_slots,
            } => {
                let expr = &proof_store.filter_exprs[*expr_idx as usize];
                let is_ec = expr_uses_ec_fn(expr);
                let mut keep = Vec::new();
                for mut mu in seq {
                    match eval_id_expr(expr, &mu.slots, &plan.vars, interner, graph, cx)? {
                        Ev::V(x) => {
                            if record_proofs && is_ec {
                                mu.filter_guards.push(LazyFilterGuard::Deferred {
                                    is_ec: true,
                                    expr_idx: *expr_idx,
                                    rule_idx: plan.rule_index as u16,
                                    assign_var: Some(var_name.clone()),
                                    var_vals: mu.slots.retain_subset(var_slots),
                                    satisfied: ebv(&x).unwrap_or(false),
                                });
                            }
                            let tid = interner.intern_term(&x, graph)?;
                            mu.slots.set(*slot, tid);
                            keep.push(mu);
                        }
                        Ev::Err => {}
                    }
                }
                seq = keep;
            }
            IdSegment::Not {
                ground_only,
                body_idx,
                var_slots,
                elts,
            } => {
                let mut keep = Vec::new();
                for mut mu in seq {
                    let seed = vec![mu.clone()];
                    let ok = eval_id_not(
                        elts,
                        seed,
                        g,
                        *ground_only,
                        &plan.vars,
                        interner,
                        graph,
                        proof_store,
                        cx,
                    )?;
                    if ok {
                        if record_proofs {
                            mu.negative_guards.push(LazyNegGuard {
                                ground_only: *ground_only,
                                body_idx: *body_idx,
                                rule_idx: plan.rule_index as u16,
                                var_vals: mu.slots.retain_subset(var_slots),
                            });
                        }
                        keep.push(mu);
                    }
                }
                seq = keep;
            }
            IdSegment::Group {
                key_slots,
                key_names,
                body,
                aggs,
                guard_label_aggs,
            } => {
                seq = eval_id_group(
                    key_slots,
                    key_names,
                    body,
                    aggs,
                    guard_label_aggs,
                    seq,
                    g,
                    plan.body_ground_only,
                    plan.rule_index,
                    &plan.vars,
                    interner,
                    graph,
                    proof_store,
                    cx,
                    record_proofs,
                )?;
            }
        }
    }

    instantiate_head_plan(plan, seq, interner, graph, cx, record_proofs)
}

fn eval_head_term(
    ht: &IdHeadTerm,
    slots: &SmallSlots,
    is_pred: bool,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
) -> Result<SrlId, ReasonerError> {
    let val = match ht {
        IdHeadTerm::Const(c) => *c,
        IdHeadTerm::Var(slot) => slots.get(*slot),
    };
    if val == UNBOUND_ID {
        return Err(ReasonerError::SrlWellformed(
            "头模板变量未绑定（良构性保证被破坏）".into(),
        ));
    }
    if is_pred {
        if let Some(nid) = interner.native_id(val) {
            if !is_dict_term_id(nid) || term_id_type(nid) != TAG_NAMED_NODE {
                return Err(ReasonerError::Unsupported(
                    "头谓语变量代入非 IRI 项（fail-closed）".into(),
                ));
            }
        } else if !matches!(interner.resolve_term(val, graph)?, Term::NamedNode(_)) {
            return Err(ReasonerError::Unsupported(
                "头谓语变量代入非 IRI 项（fail-closed）".into(),
            ));
        }
    }
    Ok(val)
}

fn instantiate_head_plan(
    plan: &CompiledRulePlan,
    seq: Vec<IdSlotRow>,
    interner: &mut SrlTermInterner,
    graph: Option<&dyn Graph>,
    cx: &mut EvalCx,
    record_proofs: bool,
) -> Result<Vec<(IdTriple, Option<IdSlotRow>)>, ReasonerError> {
    let mut out = Vec::with_capacity(seq.len());
    let mut seen: HashSet<IdTriple> = HashSet::with_capacity(seq.len());
    match &plan.head {
        IdHeadPlan::Fast { triples } => {
            for mu in seq {
                let mut produced = Vec::with_capacity(triples.len());
                for (st, pt, ot) in triples {
                    let s = eval_head_term(st, &mu.slots, false, interner, graph)?;
                    let p = eval_head_term(pt, &mu.slots, true, interner, graph)?;
                    let o = eval_head_term(ot, &mu.slots, false, interner, graph)?;
                    produced.push(IdTriple { s, p, o });
                }
                for it in produced {
                    if seen.insert(it) {
                        out.push((it, record_proofs.then(|| mu.clone())));
                    }
                }
            }
        }
        IdHeadPlan::General { templates } => {
            for mu in seq {
                let sol = plan.vars.to_solution(&mu.slots, interner, graph)?;
                let mut buf = Vec::new();
                {
                    let mut gen = super::eval::HeadGen {
                        map: HashMap::new(),
                        cx,
                    };
                    for tt in templates {
                        super::eval::instantiate_template(tt, &sol, &mut gen, &mut buf)?;
                    }
                }
                for tr in buf {
                    let s = interner.intern_term(&tr.0, graph)?;
                    let p = interner.intern_term(&Term::NamedNode(tr.1), graph)?;
                    let o = interner.intern_term(&tr.2, graph)?;
                    let it = IdTriple { s, p, o };
                    if seen.insert(it) {
                        out.push((it, record_proofs.then(|| mu.clone())));
                    }
                }
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_id_outputs(
    items: Vec<(IdTriple, Option<IdSlotRow>)>,
    rule_index: usize,
    stratum_idx: usize,
    round: u32,
    graph_store: &mut SrlIdGraph,
    ge_log: &mut Vec<(u32, SrlId)>,
    limits: &MaterializeLimits,
    proof_store: &mut SrlProofStore,
    proof_limits: &SrlProofLimits,
    proof_truncated: &mut bool,
    record_proofs: bool,
    vars: &CompiledRuleVars,
) -> Result<Vec<u32>, ReasonerError> {
    merge_id_outputs_with_dag(
        items,
        rule_index,
        stratum_idx,
        round,
        graph_store,
        ge_log,
        limits,
        proof_store,
        proof_limits,
        proof_truncated,
        record_proofs,
        vars,
        &mut |_, _| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn merge_id_outputs_with_dag(
    items: Vec<(IdTriple, Option<IdSlotRow>)>,
    rule_index: usize,
    stratum_idx: usize,
    round: u32,
    graph_store: &mut SrlIdGraph,
    ge_log: &mut Vec<(u32, SrlId)>,
    limits: &MaterializeLimits,
    proof_store: &mut SrlProofStore,
    proof_limits: &SrlProofLimits,
    proof_truncated: &mut bool,
    record_proofs: bool,
    vars: &CompiledRuleVars,
    on_derive: &mut dyn FnMut(u32, &[u32]),
) -> Result<Vec<u32>, ReasonerError> {
    let mut newly_added = Vec::new();
    for (it, mu_opt) in items {
        let (fidx, became_alive) = graph_store.insert_fact(it, false);
        if became_alive {
            if graph_store.live_total_len() as u64 > limits.max_derived_triples {
                return Err(ReasonerError::QuotaExceeded {
                    what: "SRL 求值图三元组",
                    actual: graph_store.live_total_len() as u64,
                    max: limits.max_derived_triples,
                });
            }
            ge_log.push((fidx, it.p));
            newly_added.push(fidx);
            if let Some(mu) = mu_opt {
                on_derive(fidx, &mu.positive_premises);
                if record_proofs {
                    if !*proof_truncated && proof_store.len() < proof_limits.max_proof_steps {
                        proof_store.insert(CompactDerivation {
                            conclusion_fact_idx: fidx,
                            rule_index: Some(rule_index as u16),
                            stratum: stratum_idx as u16,
                            round,
                            is_data_block: false,
                            bindings: mu.slots.collect_assigned_public(vars),
                            positive_premises: mu.positive_premises,
                            negative_guards: mu.negative_guards,
                            filter_guards: mu.filter_guards,
                        });
                    } else {
                        *proof_truncated = true;
                    }
                }
            } else {
                on_derive(fidx, &[]);
            }
        }
    }
    Ok(newly_added)
}

pub(crate) type SrlIdClosureOutput = (
    SrlIdGraph,
    SrlTermInterner,
    SrlProofStore,
    SrlRunStats,
    bool,
    Vec<u32>,
);

/// 顶层 `SrlRuleSet` + 已编译 `SrlIdGraph` 核心执行器（Gauss-Seidel Semi-Naive）
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_srl_id_closure(
    rs: &SrlRuleSet,
    strata: &[Stratum],
    mut graph_store: SrlIdGraph,
    mut interner: SrlTermInterner,
    native_graph: Option<&dyn Graph>,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
    proof_limits: &SrlProofLimits,
    record_proofs: bool,
) -> Result<SrlIdClosureOutput, ReasonerError> {
    if !rs.imports.is_empty() {
        return Err(ReasonerError::Unsupported(format!(
            "IMPORTS 未经解析（{} 项）——注册期须先经 SrlImportResolver 合并（T4，ADR-S2-5）",
            rs.imports.len()
        )));
    }
    let rules: Vec<&SrlRule> = rs.rules().collect();
    let now = Term::Literal(Literal {
        lexical: DateTime::now_utc().to_lexical(),
        datatype: Some(NamedNode::new(XSD_DATETIME)),
        lang: None,
        dir: None,
    });
    let mut cx = EvalCx {
        fne,
        now,
        bnode_serial: 0,
    };

    let mut proof_store = SrlProofStore {
        rule_ids: rules.iter().map(|r| r.id.clone()).collect(),
        ..Default::default()
    };
    let mut plans = Vec::with_capacity(rules.len());
    for (ri, r) in rules.iter().enumerate() {
        plans.push(compile_rule_plan(
            ri,
            r,
            &mut interner,
            native_graph,
            &mut proof_store,
        )?);
    }

    let d = super::eval::instantiate_data(rs, &mut cx)?;
    let mut ge_log: Vec<(u32, SrlId)> = Vec::new();
    let mut derived_order: Vec<u32> = Vec::new();
    let mut proof_truncated = false;

    for t in d.iter() {
        let s = interner.intern_term(&t.0, native_graph)?;
        let p = interner.intern_term(&Term::NamedNode(t.1.clone()), native_graph)?;
        let o = interner.intern_term(&t.2, native_graph)?;
        let it = IdTriple { s, p, o };
        let (fidx, became_alive) = graph_store.insert_fact(it, false);
        if became_alive {
            if graph_store.live_total_len() as u64 > limits.max_derived_triples {
                return Err(ReasonerError::QuotaExceeded {
                    what: "SRL 求值图三元组",
                    actual: graph_store.live_total_len() as u64,
                    max: limits.max_derived_triples,
                });
            }
            ge_log.push((fidx, p));
            derived_order.push(fidx);
            if record_proofs {
                if !proof_truncated && proof_store.len() < proof_limits.max_proof_steps {
                    proof_store.insert(CompactDerivation {
                        conclusion_fact_idx: fidx,
                        rule_index: None,
                        stratum: 0,
                        round: 0,
                        is_data_block: true,
                        bindings: Vec::new(),
                        positive_premises: Vec::new(),
                        negative_guards: Vec::new(),
                        filter_guards: Vec::new(),
                    });
                } else {
                    proof_truncated = true;
                }
            }
        }
    }

    let mut stats = SrlRunStats::default();
    for (stratum_idx, st) in strata.iter().enumerate() {
        for &ri in &st.once {
            let plan = &plans[ri];
            let items = eval_rule_with_plan(
                plan,
                &mut graph_store,
                &mut interner,
                native_graph,
                &proof_store,
                &mut cx,
                record_proofs,
                None,
            )?;
            let added = merge_id_outputs(
                items,
                ri,
                stratum_idx,
                0,
                &mut graph_store,
                &mut ge_log,
                limits,
                &mut proof_store,
                proof_limits,
                &mut proof_truncated,
                record_proofs,
                &plan.vars,
            )?;
            derived_order.extend(added);
        }

        let mut rule_cursor = vec![ge_log.len(); st.general.len()];
        let mut rounds: u32 = 0;
        loop {
            rounds += 1;
            if rounds > limits.max_rounds {
                return Err(ReasonerError::QuotaExceeded {
                    what: "SRL do-while 迭代轮数",
                    actual: u64::from(rounds),
                    max: u64::from(limits.max_rounds),
                });
            }
            let mut finished = true;
            for (pos, &ri) in st.general.iter().enumerate() {
                let plan = &plans[ri];
                if rounds == 1 {
                    let pre_merge_len = ge_log.len();
                    let items = eval_rule_with_plan(
                        plan,
                        &mut graph_store,
                        &mut interner,
                        native_graph,
                        &proof_store,
                        &mut cx,
                        record_proofs,
                        None,
                    )?;
                    let added = merge_id_outputs(
                        items,
                        ri,
                        stratum_idx,
                        rounds,
                        &mut graph_store,
                        &mut ge_log,
                        limits,
                        &mut proof_store,
                        proof_limits,
                        &mut proof_truncated,
                        record_proofs,
                        &plan.vars,
                    )?;
                    rule_cursor[pos] = pre_merge_len;
                    if !added.is_empty() {
                        derived_order.extend(added);
                        finished = false;
                    }
                    continue;
                }

                // Round >= 2: Gauss-Seidel Semi-Naive
                if plan.body_ground_only || plan.total_pos_pats == 0 {
                    rule_cursor[pos] = ge_log.len();
                    continue;
                }
                let cursor_start = rule_cursor[pos];
                if cursor_start >= ge_log.len() {
                    continue;
                }
                let delta_has_hit = plan.has_wildcard_pos_pred || {
                    ge_log[cursor_start..]
                        .iter()
                        .any(|&(_, pred)| plan.pos_pred_ids.contains(&pred))
                };
                if !delta_has_hit {
                    rule_cursor[pos] = ge_log.len();
                    continue;
                }

                let pre_merge_len = ge_log.len();
                let mut rule_items: Vec<(IdTriple, Option<IdSlotRow>)> = Vec::new();
                let mut pat_offset = 0usize;
                for seg in &plan.segments {
                    if let IdSegment::Bgp(pats) = seg {
                        for (local_i, pat) in pats.iter().enumerate() {
                            let d_idxs: Vec<u32> = match pat.p {
                                IdPatTerm::Const(c) => ge_log[cursor_start..pre_merge_len]
                                    .iter()
                                    .filter_map(|&(fidx, pr)| (pr == c).then_some(fidx))
                                    .collect(),
                                _ => ge_log[cursor_start..pre_merge_len]
                                    .iter()
                                    .map(|&(fidx, _)| fidx)
                                    .collect(),
                            };
                            if !d_idxs.is_empty() {
                                let part = eval_rule_with_plan(
                                    plan,
                                    &mut graph_store,
                                    &mut interner,
                                    native_graph,
                                    &proof_store,
                                    &mut cx,
                                    record_proofs,
                                    Some((pat_offset + local_i, &d_idxs)),
                                )?;
                                rule_items.extend(part);
                            }
                        }
                        pat_offset += pats.len();
                    }
                }
                let added = merge_id_outputs(
                    rule_items,
                    ri,
                    stratum_idx,
                    rounds,
                    &mut graph_store,
                    &mut ge_log,
                    limits,
                    &mut proof_store,
                    proof_limits,
                    &mut proof_truncated,
                    record_proofs,
                    &plan.vars,
                )?;
                rule_cursor[pos] = pre_merge_len;
                if !added.is_empty() {
                    derived_order.extend(added);
                    finished = false;
                }
            }
            if finished {
                break;
            }
        }
        stats.rounds = stats.rounds.saturating_add(rounds);
    }

    Ok((
        graph_store,
        interner,
        proof_store,
        stats,
        proof_truncated,
        derived_order,
    ))
}

/// 现有 `SrlGraph` 统一出口调度（复用整数内核 + Semi-Naive）
pub(crate) fn eval_srl_graph_via_id(
    rs: &SrlRuleSet,
    strata: &[Stratum],
    base: &SrlGraph,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
    proof_limits: &SrlProofLimits,
    record_proofs: bool,
) -> Result<SrlEvalWithProofsResult, ReasonerError> {
    let mut interner = SrlTermInterner::default();
    let mut graph_store = SrlIdGraph::new(false);
    graph_store.reserve_hint(base.len());
    for (s, p, o) in base.iter() {
        let sid = interner.intern_term(s, None)?;
        let pid = interner.intern_term(&Term::NamedNode(p.clone()), None)?;
        let oid = interner.intern_term(o, None)?;
        graph_store.insert_fact(
            IdTriple {
                s: sid,
                p: pid,
                o: oid,
            },
            true,
        );
    }
    graph_store.seal_base();

    let (graph_store, mut interner, proof_store, stats, proof_truncated, _) = run_srl_id_closure(
        rs,
        strata,
        graph_store,
        interner,
        None,
        fne,
        limits,
        proof_limits,
        record_proofs,
    )?;

    let derived = graph_store.materialize_derived(&mut interner, None)?;
    let derivations = if record_proofs {
        proof_store.materialize_all(&graph_store, &mut interner, None)?
    } else {
        HashMap::new()
    };
    Ok(SrlEvalWithProofsResult {
        derived,
        stats,
        derivations,
        proof_truncated,
    })
}

/// 原生 storage 快照零解码直通求值（Issue #152 `T-02`, `T-03`）
pub fn eval_ruleset_on_native_snapshot(
    rs: &SrlRuleSet,
    strata: &[Stratum],
    graph: &dyn Graph,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
    proof_limits: &SrlProofLimits,
    opts: &SrlNativeEvalOptions<'_>,
) -> Result<SrlNativeEvalResult, ReasonerError> {
    let mut interner = SrlTermInterner::default();
    let mut graph_store = SrlIdGraph::new(false);
    let mut pred_pruned = false;

    let load_single_graph = |g_opt: Option<&NamedNode>,
                             filter: Option<&BTreeSet<NamedNode>>,
                             interner: &mut SrlTermInterner,
                             graph_store: &mut SrlIdGraph|
     -> Result<(), ReasonerError> {
        if graph.supports_native_term_ids() {
            let g_res = graph.resolve_graph_id(g_opt);
            check_scan_err(graph)?;
            let g_id = match g_res {
                ResolvedGraphId::Found(id) => id,
                ResolvedGraphId::NotFound => return Ok(()),
                ResolvedGraphId::Unsupported => {
                    return Err(ReasonerError::Storage(
                        StorageError::Unsupported.to_string(),
                    ))
                }
            };
            if let Some(preds) = filter {
                for p in preds {
                    let gp = graph.resolve_graph_pred_ids(g_opt, p);
                    check_scan_err(graph)?;
                    let ResolvedGraphPred::Found(fg_id, p_ord) = gp else {
                        continue;
                    };
                    let p_id = interner.intern_native_pred(p_ord, graph)?;
                    let Some(mut cursor) =
                        graph.open_id_scan_cursor(fg_id, None, Some(p_ord), None)
                    else {
                        check_scan_err(graph)?;
                        continue;
                    };
                    for row in cursor.by_ref() {
                        let (s_raw, _p_raw, o_raw) =
                            row.map_err(|e| ReasonerError::Storage(e.to_string()))?;
                        let s_id = interner.intern_native(s_raw);
                        let o_id = interner.intern_native(o_raw);
                        graph_store.insert_fact(
                            IdTriple {
                                s: s_id,
                                p: p_id,
                                o: o_id,
                            },
                            true,
                        );
                    }
                    check_scan_err(graph)?;
                }
            } else {
                let Some(mut cursor) = graph.open_id_scan_cursor(g_id, None, None, None) else {
                    check_scan_err(graph)?;
                    return Ok(());
                };
                for row in cursor.by_ref() {
                    let (s_raw, p_ord, o_raw) =
                        row.map_err(|e| ReasonerError::Storage(e.to_string()))?;
                    let s_id = interner.intern_native(s_raw);
                    let p_id = interner.intern_native_pred(p_ord, graph)?;
                    let o_id = interner.intern_native(o_raw);
                    graph_store.insert_fact(
                        IdTriple {
                            s: s_id,
                            p: p_id,
                            o: o_id,
                        },
                        true,
                    );
                }
                check_scan_err(graph)?;
            }
            return Ok(());
        }

        // 回退非原生 ID 后端（例如 MemoryGraph）
        let mut ingest_quad = |q: Quad| -> Result<(), ReasonerError> {
            let s = interner.intern_term(&q.s, Some(graph))?;
            let p = interner.intern_term(&Term::NamedNode(q.p), Some(graph))?;
            let o = interner.intern_term(&q.o, Some(graph))?;
            graph_store.insert_fact(IdTriple { s, p, o }, true);
            Ok(())
        };
        if let Some(preds) = filter {
            for p in preds {
                match g_opt {
                    None => {
                        for q in graph.quads(None, Some(p), None) {
                            ingest_quad(q)?;
                        }
                    }
                    Some(gn) => {
                        for q in graph.quads_in_graph(gn, None, Some(p), None) {
                            ingest_quad(q)?;
                        }
                    }
                }
                check_scan_err(graph)?;
            }
        } else {
            match g_opt {
                None => {
                    for q in graph.quads(None, None, None) {
                        ingest_quad(q)?;
                    }
                }
                Some(gn) => {
                    for q in graph.quads_in_graph(gn, None, None, None) {
                        ingest_quad(q)?;
                    }
                }
            }
            check_scan_err(graph)?;
        }
        Ok(())
    };

    let mut effective_pred_filter: Option<BTreeSet<NamedNode>> = opts.pred_filter.cloned();
    if let Some(ref mut set) = effective_pred_filter {
        for t in opts.targets {
            set.insert(t.1.clone());
        }
    }

    let exact_base_triples = match opts.scope {
        NativeSrlGraphScope::Default => {
            if let Some(ref f) = effective_pred_filter {
                pred_pruned = true;
                load_single_graph(None, Some(f), &mut interner, &mut graph_store)?;
                match graph.count_graph_triples(None) {
                    Some(c) => c,
                    None => {
                        check_scan_err(graph)?;
                        graph.len()
                    }
                }
            } else {
                load_single_graph(None, None, &mut interner, &mut graph_store)?;
                graph_store.total_slots()
            }
        }
        NativeSrlGraphScope::Named(gn) => {
            if let Some(ref f) = effective_pred_filter {
                pred_pruned = true;
                load_single_graph(Some(gn), Some(f), &mut interner, &mut graph_store)?;
                match graph.count_graph_triples(Some(gn)) {
                    Some(c) => c,
                    None => {
                        check_scan_err(graph)?;
                        graph.count_quads_in_graph(gn, None, None, None)
                    }
                }
            } else {
                load_single_graph(Some(gn), None, &mut interner, &mut graph_store)?;
                graph_store.total_slots()
            }
        }
        NativeSrlGraphScope::UnionDefaultAndNamed(ngs) => {
            load_single_graph(None, None, &mut interner, &mut graph_store)?;
            for ng in ngs {
                load_single_graph(Some(ng), None, &mut interner, &mut graph_store)?;
            }
            graph_store.total_slots()
        }
        NativeSrlGraphScope::NamedSet(ngs) => {
            for ng in ngs {
                load_single_graph(Some(ng), None, &mut interner, &mut graph_store)?;
            }
            graph_store.total_slots()
        }
    };

    graph_store.seal_base();
    let record_proofs = opts.collect_proofs || !opts.targets.is_empty();
    let (graph_store, interner, proof_store, stats, proof_truncated, derived_indices) =
        run_srl_id_closure(
            rs,
            strata,
            graph_store,
            interner,
            Some(graph),
            fne,
            limits,
            proof_limits,
            record_proofs,
        )?;
    let proof_records = if record_proofs { proof_store.len() } else { 0 };
    let actual_proof_truncated = if !opts.collect_proofs && opts.targets.is_empty() {
        false
    } else {
        proof_truncated
    };

    Ok(SrlNativeEvalResult {
        base_triples: exact_base_triples,
        derived_indices,
        graph: graph_store,
        interner,
        proof_store,
        stats,
        proof_records,
        proof_truncated: actual_proof_truncated,
        pred_pruned,
    })
}
