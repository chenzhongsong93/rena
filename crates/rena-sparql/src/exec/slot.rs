//! 执行期整数槽位与延迟物化支撑（Issue `#147` + Issue `#20`）。
//!
//! - [`SlotVal`]: 64-bit 统一槽位值：`0` 为 `SLOT_UNBOUND`，`0x0..=0x9`（`ordinal != 0`）为存储词典 ID，
//!   `0xA..=0xE` 为 `#151` 保序内联标量，`0xF0..=0xF5`（按 subtag 区分，避开 `DEFAULT_GRAPH = u64::MAX`）
//!   为 `EphemeralTermArena` 临时句柄。
//! - [`CanonLangKey`]: JOIN / DISTINCT / GROUP / MINUS / WCOJ / `IN` / `sameTerm` 使用的整数规范键——
//!   对无 `@lang` 语义的 ID 直接零解码走 `Direct(u64)`，仅对 `@lang` 字面量与含 `@lang` 三元组项
//!   通过 [`CanonKeyArena`] 收口 ASCII 语言标签大小写，原始 [`SlotVal`] 仍保留用于输出物化。
//! - [`VarLayout`]: 从 [`PhysicalOp`] 树迭代构建的静态变量槽位表（投影变量固定占 `0..proj_len`）。
//! - [`SlotRow`]: `<= 8` 槽位纯栈内联、超出转紧凑堆切片的执行期行表示。

use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, TriplePattern};
use crate::ast::{PathExpr, PredicatePat, ReifiedTrail, TermPat};
use crate::error::ExprError;
use crate::exec::guard::{estimate_term_bytes, MemoryScopeGuard};
use crate::exec::physical::{
    canonical_term_for_key, term_has_lang, ConcreteGraph, ExecCtx, KnnAnnCache, PhysicalOp,
    ScoreExecStats, ScoreResolver, UnionView, WallInstant, MAX_EXEC_WALLCLOCK, MAX_EXISTS_EVALS,
    RENA_KNN_SCORE_VAR, XSD_BOOLEAN, XSD_DATETIME, XSD_DECIMAL, XSD_DOUBLE, XSD_INTEGER,
};
use crate::exec::ppr::RENA_PPR_SCORE_VAR;
use crate::exec::{service::ServiceExecutor, Bindings, CustomFnResolver, ExecConfig};
use rena_rdf::dict::{
    is_dict_term_id, term_id_top_nibble, term_id_type, INLINE_TAG_BOOLEAN, INLINE_TAG_DATETIME,
};
use rena_rdf::encoded::{
    TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_NAMED_NODE, TAG_TRIPLE_TERM,
};
use rena_rdf::inline_term::{decode_inline_term_id, encode_inline_term_id};
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Graph, ResolvedTermId};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

const XSD_FLOAT_IRI: &str = "http://www.w3.org/2001/XMLSchema#float";

/// 未绑定槽位哨兵值（合法 `dict TermId` 强制 `ordinal != 0`，内联标量与临时句柄高 4 位 `>= 0xA`）。
pub const SLOT_UNBOUND: SlotVal = SlotVal(0);

/// 临时句柄高半字节（`0xF`）与 `DEFAULT_GRAPH` (`u64::MAX`) 互斥的 4-bit 子标签（occupies bits 56..60）。
pub(crate) const EPHEM_TOP_NIBBLE: u8 = 0xF;
pub(crate) const EPHEM_NAMED_NODE: u8 = 0;
pub(crate) const EPHEM_BLANK_NODE: u8 = 1;
pub(crate) const EPHEM_PLAIN_LITERAL: u8 = 2;
pub(crate) const EPHEM_SPECIAL_LITERAL: u8 = 3;
pub(crate) const EPHEM_LANG_LITERAL: u8 = 4;
pub(crate) const EPHEM_TRIPLE_TERM: u8 = 5;

const EPHEM_INDEX_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;

/// 执行期 64-bit 统一槽位值。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Default)]
#[repr(transparent)]
pub struct SlotVal(pub u64);

impl SlotVal {
    #[inline]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }

    #[inline]
    pub const fn is_unbound(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn top_nibble(self) -> u8 {
        (self.0 >> 60) as u8
    }

    #[inline]
    pub const fn is_inline(self) -> bool {
        let t = self.top_nibble();
        t >= INLINE_TAG_BOOLEAN && t <= INLINE_TAG_DATETIME
    }

    #[inline]
    pub fn is_dict(self) -> bool {
        is_dict_term_id(self.0)
    }

    #[inline]
    pub const fn is_ephemeral(self) -> bool {
        self.top_nibble() == EPHEM_TOP_NIBBLE
            && self.ephemeral_subtag() <= EPHEM_TRIPLE_TERM
            && self.0 != u64::MAX
    }

    #[inline]
    pub const fn ephemeral_subtag(self) -> u8 {
        ((self.0 >> 56) & 0xF) as u8
    }

    #[inline]
    pub const fn ephemeral_index(self) -> usize {
        (self.0 & EPHEM_INDEX_MASK) as usize
    }

    #[inline]
    pub(crate) const fn from_ephemeral(subtag: u8, idx: usize) -> Self {
        let raw = ((EPHEM_TOP_NIBBLE as u64) << 60)
            | (((subtag as u64) & 0xF) << 56)
            | ((idx as u64) & EPHEM_INDEX_MASK);
        Self(raw)
    }
}

/// 保持 RDF `@lang` ASCII 大小写不敏感与三元组嵌套规范化语义的哈希/比较键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CanonLangKey {
    /// 无需语言标签规范化的槽位值（未绑定 / 内联标量 / IRI / BNode / simple dict literal / 非 lang 临时句柄）
    Direct(u64),
    /// 经 [`CanonKeyArena`] 按 `canonical_term_for_key` 规范化并去重分配的单源整型代号
    CanonId(u32),
}

/// 判断给定 `SlotVal` 是否绝不可能包含需要语言标签规范化的字段。
#[inline]
pub(crate) fn slot_val_needs_canon_lookup(val: SlotVal) -> bool {
    if val.is_unbound() || val.is_inline() {
        return false;
    }
    if val.is_ephemeral() {
        matches!(
            val.ephemeral_subtag(),
            EPHEM_LANG_LITERAL | EPHEM_TRIPLE_TERM
        )
    } else if val.is_dict() {
        matches!(term_id_type(val.0), TAG_LITERAL_HASH | TAG_TRIPLE_TERM)
    } else {
        true
    }
}

/// 从查询计划与投影变量表静态编译的槽位布局（投影变量固定占 `0..proj_len`）。
#[derive(Debug, Clone)]
pub struct VarLayout {
    proj_len: usize,
    vars: Vec<String>,
    index_by_name: HashMap<String, usize>,
}

impl VarLayout {
    /// 迭代式构建槽位表（不递归下降深树，免疫深度左深链栈溢出）。
    pub fn from_plan(op: &PhysicalOp, proj_vars: &[String]) -> Self {
        let mut vars = Vec::with_capacity(proj_vars.len() + 8);
        let mut index_by_name: HashMap<String, usize> =
            HashMap::with_capacity(proj_vars.len() * 2 + 8);

        for name in proj_vars {
            let next = vars.len();
            vars.push(name.clone());
            index_by_name.entry(name.clone()).or_insert(next);
        }
        let proj_len = vars.len();

        let mut collector = LayoutVarCollector {
            target: CollectorTarget::Build {
                vars: &mut vars,
                index_by_name: &mut index_by_name,
            },
        };
        collector.visit_phys_op(op);

        Self {
            proj_len,
            vars,
            index_by_name,
        }
    }

    pub(crate) fn collect_op_slots_into(
        &self,
        op: &PhysicalOp,
        out: &mut std::collections::HashSet<usize>,
    ) {
        let mut collector = LayoutVarCollector {
            target: CollectorTarget::CollectSlots { layout: self, out },
        };
        collector.visit_phys_op(op);
    }

    pub(crate) fn collect_expr_slots_into(
        &self,
        expr: &Expr,
        out: &mut std::collections::HashSet<usize>,
    ) {
        let mut collector = LayoutVarCollector {
            target: CollectorTarget::CollectSlots { layout: self, out },
        };
        collector.visit_expr(expr);
    }

    pub(crate) fn collect_graph_slots_into(
        &self,
        graph: &GraphName,
        out: &mut std::collections::HashSet<usize>,
    ) {
        let mut collector = LayoutVarCollector {
            target: CollectorTarget::CollectSlots { layout: self, out },
        };
        collector.visit_graph_name(graph);
    }

    #[inline]
    pub fn proj_len(&self) -> usize {
        self.proj_len
    }

    #[inline]
    pub fn total_len(&self) -> usize {
        self.vars.len()
    }

    #[inline]
    pub fn slot_of(&self, var: &str) -> Option<usize> {
        self.index_by_name.get(var).copied()
    }

    #[inline]
    pub fn vars(&self) -> &[String] {
        &self.vars
    }

    #[inline]
    pub fn proj_vars(&self) -> &[String] {
        &self.vars[..self.proj_len]
    }
}

enum CollectorTarget<'a> {
    Build {
        vars: &'a mut Vec<String>,
        index_by_name: &'a mut HashMap<String, usize>,
    },
    CollectSlots {
        layout: &'a VarLayout,
        out: &'a mut std::collections::HashSet<usize>,
    },
}

struct LayoutVarCollector<'a> {
    target: CollectorTarget<'a>,
}

impl LayoutVarCollector<'_> {
    #[inline]
    fn add_var(&mut self, name: &str) {
        match &mut self.target {
            CollectorTarget::Build {
                vars,
                index_by_name,
            } => {
                if name == "*" || index_by_name.contains_key(name) {
                    return;
                }
                let idx = vars.len();
                let owned = name.to_string();
                vars.push(owned.clone());
                index_by_name.insert(owned, idx);
            }
            CollectorTarget::CollectSlots { layout, out } => {
                if let Some(slot) = layout.slot_of(name) {
                    out.insert(slot);
                }
            }
        }
    }

    fn visit_graph_name(&mut self, graph: &GraphName) {
        match graph {
            GraphName::Variable(v) => self.add_var(&v.0),
            GraphName::Enumerate { backfill: Some(v) } => self.add_var(&v.0),
            GraphName::Default
            | GraphName::Named(_)
            | GraphName::DefaultSource(_)
            | GraphName::Enumerate { backfill: None } => {}
        }
    }

    fn visit_term_pat(&mut self, pat: &TermPat) {
        let mut stack = vec![pat];
        while let Some(cur) = stack.pop() {
            match cur {
                TermPat::Var(v) => self.add_var(v),
                TermPat::TripleTerm(tt) => {
                    stack.push(&tt.s);
                    stack.push(&tt.p);
                    stack.push(&tt.o);
                }
                TermPat::Reified(rf) => {
                    stack.push(&rf.s);
                    stack.push(&rf.p);
                    stack.push(&rf.o);
                    for trail in &rf.trail {
                        match trail {
                            ReifiedTrail::Reifier(tp) => stack.push(tp),
                            ReifiedTrail::Block(pats) => {
                                for p in pats {
                                    stack.push(&p.s);
                                    if let PredicatePat::Path(PathExpr::Iri(v)) = &p.p {
                                        if let Some(name) = v.strip_prefix('?') {
                                            self.add_var(name);
                                        }
                                    }
                                    stack.push(&p.o);
                                }
                            }
                        }
                    }
                }
                TermPat::Iri(_) | TermPat::Literal(..) | TermPat::BlankNode(_) => {}
            }
        }
    }

    fn visit_triple_pat(&mut self, pat: &TriplePattern) {
        self.visit_term_pat(&pat.s);
        if let PredicatePat::Path(path) = &pat.p {
            self.visit_path_expr(path);
        }
        self.visit_term_pat(&pat.o);
    }

    fn visit_path_expr(&mut self, path: &PathExpr) {
        let mut stack = vec![path];
        while let Some(cur) = stack.pop() {
            match cur {
                PathExpr::Iri(s) => {
                    if let Some(name) = s.strip_prefix('?') {
                        self.add_var(name);
                    }
                }
                PathExpr::Inverse(inner)
                | PathExpr::ZeroOrOne(inner)
                | PathExpr::ZeroOrMore(inner)
                | PathExpr::OneOrMore(inner) => stack.push(inner),
                PathExpr::Sequence(l, r) | PathExpr::Alternative(l, r) => {
                    stack.push(l);
                    stack.push(r);
                }
                PathExpr::Negated { .. } => {}
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        let mut expr_stack: Vec<&Expr> = vec![expr];
        let mut gp_stack: Vec<&GraphPattern> = Vec::new();
        loop {
            if let Some(cur) = expr_stack.pop() {
                match cur {
                    Expr::Variable(v) => self.add_var(&v.0),
                    Expr::Term(_) => {}
                    Expr::Not(inner) => expr_stack.push(inner),
                    Expr::And(l, r)
                    | Expr::Or(l, r)
                    | Expr::Eq(l, r)
                    | Expr::Ne(l, r)
                    | Expr::Lt(l, r)
                    | Expr::Le(l, r)
                    | Expr::Gt(l, r)
                    | Expr::Ge(l, r)
                    | Expr::Add(l, r)
                    | Expr::Sub(l, r)
                    | Expr::Mul(l, r)
                    | Expr::Div(l, r) => {
                        expr_stack.push(l);
                        expr_stack.push(r);
                    }
                    Expr::FunctionCall { args, .. } => {
                        for arg in args {
                            expr_stack.push(arg);
                        }
                    }
                    Expr::Exists(gp) | Expr::NotExists(gp) => gp_stack.push(gp),
                }
            } else if let Some(gp) = gp_stack.pop() {
                match gp {
                    GraphPattern::Bgp(pats) => {
                        for p in pats {
                            self.visit_triple_pat(p);
                        }
                    }
                    GraphPattern::Path {
                        subject,
                        path,
                        object,
                    } => {
                        self.visit_term_pat(subject);
                        self.visit_path_expr(path);
                        self.visit_term_pat(object);
                    }
                    GraphPattern::Filter { expr, inner } => {
                        expr_stack.push(expr);
                        gp_stack.push(inner);
                    }
                    GraphPattern::LeftJoin { left, right, expr } => {
                        gp_stack.push(left);
                        gp_stack.push(right);
                        if let Some(e) = expr {
                            expr_stack.push(e);
                        }
                    }
                    GraphPattern::Join(l, r)
                    | GraphPattern::Union(l, r)
                    | GraphPattern::Minus(l, r)
                    | GraphPattern::SemiJoin { left: l, right: r }
                    | GraphPattern::AntiJoin { left: l, right: r } => {
                        gp_stack.push(l);
                        gp_stack.push(r);
                    }
                    GraphPattern::Graph { graph, inner } => {
                        self.visit_graph_name(graph);
                        gp_stack.push(inner);
                    }
                    GraphPattern::Values { vars, .. } => {
                        for v in vars {
                            self.add_var(&v.0);
                        }
                    }
                    GraphPattern::Subquery {
                        algebra,
                        projection,
                    } => {
                        for v in projection {
                            self.add_var(&v.0);
                        }
                        gp_stack.push(algebra);
                    }
                    GraphPattern::Group {
                        inner,
                        group_vars,
                        aggregations,
                    } => {
                        gp_stack.push(inner);
                        for v in group_vars {
                            self.add_var(&v.0);
                        }
                        for (v, agg) in aggregations {
                            self.add_var(&v.0);
                            match agg {
                                AggExpr::Count { expr: Some(e), .. }
                                | AggExpr::Sum { expr: e, .. }
                                | AggExpr::Min { expr: e, .. }
                                | AggExpr::Max { expr: e, .. }
                                | AggExpr::Avg { expr: e, .. }
                                | AggExpr::GroupConcat { expr: e, .. }
                                | AggExpr::Sample { expr: e, .. } => expr_stack.push(e),
                                AggExpr::Count { expr: None, .. } => {}
                            }
                        }
                    }
                    GraphPattern::Extend { inner, var, expr } => {
                        self.add_var(&var.0);
                        expr_stack.push(expr);
                        gp_stack.push(inner);
                    }
                    GraphPattern::Project { inner, projection } => {
                        for v in projection {
                            self.add_var(&v.0);
                        }
                        gp_stack.push(inner);
                    }
                    GraphPattern::Distinct(inner)
                    | GraphPattern::Reduced(inner)
                    | GraphPattern::Slice { inner, .. } => gp_stack.push(inner),
                    GraphPattern::OrderBy { inner, conditions } => {
                        gp_stack.push(inner);
                        for (e, _) in conditions {
                            expr_stack.push(e);
                        }
                    }
                    GraphPattern::Service {
                        endpoint, inner, ..
                    } => {
                        self.visit_term_pat(endpoint);
                        gp_stack.push(inner);
                    }
                    GraphPattern::Empty => {}
                }
            } else {
                break;
            }
        }
    }

    fn visit_phys_op(&mut self, op: &PhysicalOp) {
        let mut stack: Vec<&PhysicalOp> = vec![op];
        while let Some(cur) = stack.pop() {
            match cur {
                PhysicalOp::IndexScan { pattern, graph } => {
                    self.visit_graph_name(graph);
                    self.visit_triple_pat(pattern);
                }
                PhysicalOp::IndexRangeScan {
                    pattern,
                    graph,
                    target_var,
                    residual,
                    filter_graph,
                    ..
                } => {
                    self.visit_graph_name(graph);
                    self.visit_graph_name(filter_graph);
                    self.add_var(target_var);
                    self.visit_triple_pat(pattern);
                    if let Some(e) = residual {
                        self.visit_expr(e);
                    }
                }
                PhysicalOp::KnnScan {
                    node_var, graph, ..
                }
                | PhysicalOp::KnnAnnScan {
                    node_var, graph, ..
                }
                | PhysicalOp::ScoreScan {
                    node_var, graph, ..
                }
                | PhysicalOp::BestCandidateScan {
                    node_var, graph, ..
                } => {
                    self.visit_graph_name(graph);
                    self.add_var(node_var);
                    self.add_var(RENA_KNN_SCORE_VAR);
                }
                PhysicalOp::PprScan {
                    node_var,
                    seed_var,
                    graph,
                    ..
                } => {
                    self.visit_graph_name(graph);
                    self.add_var(node_var);
                    self.add_var(RENA_PPR_SCORE_VAR);
                    if let Some(sv) = seed_var {
                        self.add_var(sv);
                    }
                }
                PhysicalOp::PprPipe {
                    input,
                    node_var,
                    seed_var,
                    graph,
                    ..
                } => {
                    self.visit_graph_name(graph);
                    self.add_var(node_var);
                    self.add_var(RENA_PPR_SCORE_VAR);
                    self.add_var(seed_var);
                    stack.push(input);
                }
                PhysicalOp::ScorePipe {
                    input,
                    node_var,
                    graph,
                    ..
                } => {
                    self.visit_graph_name(graph);
                    self.add_var(node_var);
                    self.add_var(RENA_KNN_SCORE_VAR);
                    stack.push(input);
                }
                PhysicalOp::Join { left, right, .. } | PhysicalOp::Union(left, right) => {
                    stack.push(left);
                    stack.push(right);
                }
                PhysicalOp::LeftJoin {
                    left,
                    right,
                    expr,
                    graph,
                } => {
                    self.visit_graph_name(graph);
                    if let Some(e) = expr {
                        self.visit_expr(e);
                    }
                    stack.push(left);
                    stack.push(right);
                }
                PhysicalOp::Minus { left, right, graph } => {
                    self.visit_graph_name(graph);
                    stack.push(left);
                    stack.push(right);
                }
                PhysicalOp::SemiJoin {
                    left,
                    right,
                    keys,
                    graph,
                }
                | PhysicalOp::AntiJoin {
                    left,
                    right,
                    keys,
                    graph,
                } => {
                    self.visit_graph_name(graph);
                    for k in keys {
                        self.add_var(&k.0);
                    }
                    stack.push(left);
                    stack.push(right);
                }
                PhysicalOp::Filter { input, expr, graph } => {
                    self.visit_graph_name(graph);
                    self.visit_expr(expr);
                    stack.push(input);
                }
                PhysicalOp::Extend {
                    input,
                    var,
                    expr,
                    graph,
                } => {
                    self.visit_graph_name(graph);
                    self.add_var(&var.0);
                    self.visit_expr(expr);
                    stack.push(input);
                }
                PhysicalOp::Values { vars, .. } => {
                    for v in vars {
                        self.add_var(&v.0);
                    }
                }
                PhysicalOp::Group {
                    input,
                    group_vars,
                    aggregations,
                } => {
                    for v in group_vars {
                        self.add_var(&v.0);
                    }
                    for (v, agg) in aggregations {
                        self.add_var(&v.0);
                        match agg {
                            AggExpr::Count { expr: Some(e), .. }
                            | AggExpr::Sum { expr: e, .. }
                            | AggExpr::Min { expr: e, .. }
                            | AggExpr::Max { expr: e, .. }
                            | AggExpr::Avg { expr: e, .. }
                            | AggExpr::GroupConcat { expr: e, .. }
                            | AggExpr::Sample { expr: e, .. } => self.visit_expr(e),
                            AggExpr::Count { expr: None, .. } => {}
                        }
                    }
                    stack.push(input);
                }
                PhysicalOp::Project { input, projection } => {
                    for v in projection {
                        self.add_var(&v.0);
                    }
                    stack.push(input);
                }
                PhysicalOp::Distinct(inner)
                | PhysicalOp::Reduced(inner)
                | PhysicalOp::Slice { input: inner, .. } => stack.push(inner),
                PhysicalOp::OrderBy { input, conditions } => {
                    for (e, _) in conditions {
                        self.visit_expr(e);
                    }
                    stack.push(input);
                }
                PhysicalOp::Service {
                    endpoint, inner, ..
                } => {
                    self.visit_term_pat(endpoint);
                    stack.push(inner);
                }
                PhysicalOp::PathScan {
                    subject,
                    path,
                    object,
                    graph,
                } => {
                    self.visit_graph_name(graph);
                    self.visit_term_pat(subject);
                    self.visit_path_expr(path);
                    self.visit_term_pat(object);
                }
                PhysicalOp::BackfillGraphVar { input, var, hidden } => {
                    self.add_var(&var.0);
                    self.add_var(&hidden.0);
                    stack.push(input);
                }
                PhysicalOp::Leapfrog {
                    atoms,
                    var_order,
                    graph,
                } => {
                    self.visit_graph_name(graph);
                    for v in var_order {
                        self.add_var(&v.0);
                    }
                    for atom in atoms {
                        self.visit_triple_pat(atom);
                    }
                }
                PhysicalOp::GraphNames { graph } => self.visit_graph_name(graph),
                PhysicalOp::ForEachGraph { graph, inner } => {
                    self.visit_graph_name(graph);
                    stack.push(inner);
                }
                PhysicalOp::Empty => {}
            }
        }
    }
}

const INLINE_ROW_SLOTS: usize = 8;

/// 单条 `SlotRow` 堆内存估算字节（含结构体本身及 `> 8` 槽时的 `Box<[SlotVal]>` 分配）。
#[inline]
pub(crate) fn slot_row_heap_bytes(row_len: usize) -> u64 {
    let base = std::mem::size_of::<SlotRow>() as u64;
    if row_len > INLINE_ROW_SLOTS {
        base.saturating_add((row_len as u64).saturating_mul(8))
            .saturating_add(16)
    } else {
        base
    }
}

/// `FlatJoinTable` 单行留存内存估算字节（含 `SlotRow` 本体、索引键与槽位元数据）。
#[inline]
pub(crate) fn flat_join_row_bytes(row_len: usize, common_len: usize) -> u64 {
    slot_row_heap_bytes(row_len)
        .saturating_add((common_len as u64).saturating_mul(16))
        .saturating_add(48)
}

#[derive(Clone, Debug)]
enum SlotRowInner {
    Inline {
        len: u8,
        slots: [SlotVal; INLINE_ROW_SLOTS],
    },
    Heap(Box<[SlotVal]>),
}

/// 紧凑定长槽位行：`<= 8` 变量零堆内联，超过则退化为紧凑 `Box<[SlotVal]>`。
#[derive(Clone, Debug)]
pub struct SlotRow(SlotRowInner);

impl SlotRow {
    #[inline]
    pub fn new(len: usize) -> Self {
        if len <= INLINE_ROW_SLOTS {
            Self(SlotRowInner::Inline {
                len: len as u8,
                slots: [SLOT_UNBOUND; INLINE_ROW_SLOTS],
            })
        } else {
            Self(SlotRowInner::Heap(
                vec![SLOT_UNBOUND; len].into_boxed_slice(),
            ))
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            SlotRowInner::Inline { len, .. } => *len as usize,
            SlotRowInner::Heap(s) => s.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_inline(&self) -> bool {
        matches!(self.0, SlotRowInner::Inline { .. })
    }

    #[inline]
    pub fn get(&self, idx: usize) -> SlotVal {
        self.as_slice().get(idx).copied().unwrap_or(SLOT_UNBOUND)
    }

    #[inline]
    pub fn set(&mut self, idx: usize, val: SlotVal) {
        if let Some(slot) = self.as_mut_slice().get_mut(idx) {
            *slot = val;
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[SlotVal] {
        match &self.0 {
            SlotRowInner::Inline { len, slots } => &slots[..(*len as usize)],
            SlotRowInner::Heap(s) => s,
        }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [SlotVal] {
        match &mut self.0 {
            SlotRowInner::Inline { len, slots } => &mut slots[..(*len as usize)],
            SlotRowInner::Heap(s) => s,
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.as_mut_slice().fill(SLOT_UNBOUND);
    }

    #[inline]
    pub fn copy_from_row(&mut self, src: &SlotRow) {
        let dst = self.as_mut_slice();
        let src = src.as_slice();
        let n = dst.len().min(src.len());
        dst[..n].copy_from_slice(&src[..n]);
        if dst.len() > n {
            dst[n..].fill(SLOT_UNBOUND);
        }
    }
}

/// 归类仅存在内存 / BIND / VALUES 中的 [`Term`] 的临时子标签。
#[inline]
pub(crate) fn classify_ephemeral_term(term: &Term) -> u8 {
    match term {
        Term::NamedNode(_) => EPHEM_NAMED_NODE,
        Term::BlankNode(_) => EPHEM_BLANK_NODE,
        Term::Triple(_) => EPHEM_TRIPLE_TERM,
        Term::Literal(l) => {
            if l.lang.is_some() {
                EPHEM_LANG_LITERAL
            } else if matches!(
                l.datatype.as_ref().map(|d| d.0.as_str()),
                Some(
                    XSD_BOOLEAN
                        | XSD_INTEGER
                        | XSD_DECIMAL
                        | XSD_DOUBLE
                        | XSD_FLOAT_IRI
                        | XSD_DATETIME
                )
            ) {
                EPHEM_SPECIAL_LITERAL
            } else {
                EPHEM_PLAIN_LITERAL
            }
        }
    }
}

/// 未入快照词典的查询期常量 / 内存图 Term 临时整数映射区（受 `MemoryScopeGuard` 监管）。
pub(crate) struct EphemeralTermArena {
    terms: Vec<Term>,
    by_term: HashMap<Term, SlotVal>,
    mem: MemoryScopeGuard,
}

impl EphemeralTermArena {
    pub(crate) fn new() -> Self {
        Self {
            terms: Vec::new(),
            by_term: HashMap::new(),
            mem: MemoryScopeGuard::new(),
        }
    }

    pub(crate) fn intern(&mut self, term: &Term) -> Result<SlotVal, ExprError> {
        if let Some(&existing) = self.by_term.get(term) {
            return Ok(existing);
        }
        let subtag = classify_ephemeral_term(term);
        let idx = self.terms.len();
        if (idx as u64) > EPHEM_INDEX_MASK {
            return Err(ExprError::ResourceLimit(
                "ephemeral term arena capacity exceeded".into(),
            ));
        }
        if self.mem.has_lease() {
            let delta = estimate_term_bytes(term).saturating_add(64);
            self.mem.charge(delta)?;
        }
        let handle = SlotVal::from_ephemeral(subtag, idx);
        let owned = term.clone();
        self.terms.push(owned.clone());
        self.by_term.insert(owned, handle);
        Ok(handle)
    }

    #[inline]
    pub(crate) fn get(&self, val: SlotVal) -> Option<&Term> {
        if !val.is_ephemeral() {
            return None;
        }
        self.terms.get(val.ephemeral_index())
    }
}

/// `@lang` / 嵌套 `TripleTerm(@lang)` 规范化整型键映射区（受 `MemoryScopeGuard` 监管）。
pub(crate) struct CanonKeyArena {
    canon_terms: Vec<Term>,
    by_canon: HashMap<Term, u32>,
    by_raw: HashMap<u64, CanonLangKey>,
    mem: MemoryScopeGuard,
}

impl CanonKeyArena {
    pub(crate) fn new() -> Self {
        Self {
            canon_terms: Vec::new(),
            by_canon: HashMap::new(),
            by_raw: HashMap::new(),
            mem: MemoryScopeGuard::new(),
        }
    }

    #[inline]
    pub(crate) fn get_cached(&self, raw: u64) -> Option<CanonLangKey> {
        self.by_raw.get(&raw).copied()
    }

    pub(crate) fn intern_decoded(
        &mut self,
        raw: u64,
        term: &Term,
    ) -> Result<CanonLangKey, ExprError> {
        if let Some(&cached) = self.by_raw.get(&raw) {
            return Ok(cached);
        }
        let key = if !term_has_lang(term) {
            CanonLangKey::Direct(raw)
        } else {
            let canon = canonical_term_for_key(term);
            if let Some(&id) = self.by_canon.get(&canon) {
                CanonLangKey::CanonId(id)
            } else {
                let id_usize = self.canon_terms.len();
                let id = u32::try_from(id_usize).map_err(|_| {
                    ExprError::ResourceLimit("canonical lang arena capacity exceeded".into())
                })?;
                if self.mem.has_lease() {
                    let delta = estimate_term_bytes(&canon).saturating_add(64);
                    self.mem.charge(delta)?;
                }
                self.canon_terms.push(canon.clone());
                self.by_canon.insert(canon, id);
                CanonLangKey::CanonId(id)
            }
        };
        if self.mem.has_lease() {
            self.mem.charge(24)?;
        }
        self.by_raw.insert(raw, key);
        Ok(key)
    }
}

const DECODE_L1_CAP: usize = 4096;
const DECODE_L1_MAX_BYTES: u64 = 128 * 1024;

#[derive(Clone)]
struct DecodeL1Slot {
    id: u64,
    term: Term,
    est_bytes: u64,
}

/// 词典 `TermId -> Term` 有界 L1 解码缓存（固定最多 4096 槽位，避免热点重复冷/字典解码）。
pub(crate) struct DecodeL1Cache {
    slots: Vec<Option<DecodeL1Slot>>,
    total_bytes: u64,
    evicts_since_adjust: u16,
    mem: MemoryScopeGuard,
}

impl DecodeL1Cache {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            total_bytes: 0,
            evicts_since_adjust: 0,
            mem: MemoryScopeGuard::new(),
        }
    }

    #[inline]
    fn slot_index(id: u64) -> usize {
        // SplitMix64 混洗确保连续 ordinal 低碰撞覆盖 4096 槽位
        let mut z = id.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) as usize) & (DECODE_L1_CAP - 1)
    }

    #[inline]
    pub(crate) fn get(&self, id: u64) -> Option<&Term> {
        if self.slots.is_empty() {
            return None;
        }
        let idx = Self::slot_index(id);
        match self.slots.get(idx).and_then(|o| o.as_ref()) {
            Some(entry) if entry.id == id => Some(&entry.term),
            _ => None,
        }
    }

    pub(crate) fn insert(&mut self, id: u64, term: Term) -> Result<(), ExprError> {
        if self.slots.is_empty() {
            self.slots.resize_with(DECODE_L1_CAP, || None);
        }
        let idx = Self::slot_index(id);
        let new_bytes = if self.mem.has_lease() {
            estimate_term_bytes(&term)
        } else {
            0
        };
        let old_bytes = self.slots[idx].as_ref().map_or(0, |e| e.est_bytes);
        let projected_bytes = self
            .total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        if projected_bytes > DECODE_L1_MAX_BYTES {
            return Ok(());
        }
        if self.mem.has_lease() {
            self.total_bytes = projected_bytes;
            if new_bytes > old_bytes {
                self.mem.charge(new_bytes - old_bytes)?;
            } else {
                self.evicts_since_adjust = self.evicts_since_adjust.wrapping_add(1);
                if self.evicts_since_adjust & 255 == 0 {
                    self.mem.adjust_to(self.total_bytes)?;
                }
            }
        } else {
            self.total_bytes = projected_bytes;
        }
        self.slots[idx] = Some(DecodeL1Slot {
            id,
            term,
            est_bytes: new_bytes,
        });
        Ok(())
    }
}

/// 若给定 `SlotVal` 为固定静态可判断类型且与其它字面量值域绝不交叉，则 `top_nibble` 即可定域；
/// 注意仅对 `TAG_NAMED_NODE` / `TAG_BLANK_NODE` / `TAG_LITERAL_INLINE` 成立。
#[inline]
pub(crate) fn slot_is_iri_fast(val: SlotVal) -> Option<bool> {
    if val.is_unbound() {
        return None;
    }
    if val.is_inline() {
        return Some(false);
    }
    if val.is_ephemeral() {
        return Some(val.ephemeral_subtag() == EPHEM_NAMED_NODE);
    }
    if val.is_dict() {
        return Some(term_id_type(val.0) == TAG_NAMED_NODE);
    }
    None
}

#[inline]
pub(crate) fn slot_is_blank_fast(val: SlotVal) -> Option<bool> {
    if val.is_unbound() {
        return None;
    }
    if val.is_inline() {
        return Some(false);
    }
    if val.is_ephemeral() {
        return Some(val.ephemeral_subtag() == EPHEM_BLANK_NODE);
    }
    if val.is_dict() {
        return Some(term_id_type(val.0) == TAG_BLANK_NODE);
    }
    None
}

#[inline]
pub(crate) fn slot_is_literal_fast(val: SlotVal) -> Option<bool> {
    if val.is_unbound() {
        return None;
    }
    if val.is_inline() {
        return Some(true);
    }
    if val.is_ephemeral() {
        return Some(matches!(
            val.ephemeral_subtag(),
            EPHEM_PLAIN_LITERAL | EPHEM_SPECIAL_LITERAL | EPHEM_LANG_LITERAL
        ));
    }
    if val.is_dict() {
        return Some(matches!(
            term_id_type(val.0),
            TAG_LITERAL_INLINE | TAG_LITERAL_HASH
        ));
    }
    None
}

#[inline]
pub(crate) fn slot_is_triple_fast(val: SlotVal) -> Option<bool> {
    if val.is_unbound() {
        return None;
    }
    if val.is_inline() {
        return Some(false);
    }
    if val.is_ephemeral() {
        return Some(val.ephemeral_subtag() == EPHEM_TRIPLE_TERM);
    }
    if val.is_dict() {
        return Some(term_id_type(val.0) == TAG_TRIPLE_TERM);
    }
    None
}

#[inline]
pub(crate) fn slot_inline_tag(val: SlotVal) -> Option<u8> {
    if val.is_inline() {
        Some(term_id_top_nibble(val.0))
    } else {
        None
    }
}

/// 跨流算子共享的纯 `Send` 查询级执行状态（由 [`SelectRowStream`] 持有，不借用图引用以避免自引用）。
pub(crate) struct SlotEnvState {
    pub(crate) var_layout: Arc<VarLayout>,
    pub(crate) named_graphs: Vec<NamedNode>,
    pub(crate) named_graph_ids: Option<Vec<(NamedNode, u64)>>,
    pub(crate) union_default: bool,
    pub(crate) now_lexical: String,
    pub(crate) active_default_graph: Option<NamedNode>,
    pub(crate) from_default: Vec<NamedNode>,
    pub(crate) from_named: Vec<NamedNode>,
    pub(crate) rows_seen: u64,
    pub(crate) work_ticks: u64,
    pub(crate) exists_evals: AtomicUsize,
    pub(crate) max_exists_evals: usize,
    pub(crate) exec_deadline: WallInstant,
    pub(crate) ephemeral: EphemeralTermArena,
    pub(crate) canon: CanonKeyArena,
    pub(crate) decode_cache: DecodeL1Cache,
    pub(crate) union_view: Option<UnionView>,
    pub(crate) service_executor: Option<Arc<dyn ServiceExecutor>>,
    pub(crate) custom_fn: Option<Arc<dyn CustomFnResolver + Send + Sync>>,
    pub(crate) score_registry: Option<Arc<ScoreResolver>>,
    pub(crate) score_stats: Option<Arc<ScoreExecStats>>,
    pub(crate) analyze: Option<Arc<crate::exec::analyze::AnalyzeCollector>>,
    pub(crate) active_limit_hint: Option<usize>,
}

impl SlotEnvState {
    pub(crate) fn new(
        var_layout: Arc<VarLayout>,
        named_graphs: Vec<NamedNode>,
        from_default: Vec<NamedNode>,
        from_named: Vec<NamedNode>,
        eval_now: bool,
        cfg: &ExecConfig,
    ) -> Self {
        let now_lexical = if eval_now {
            rena_rdf::datetime::DateTime::now_utc().to_lexical()
        } else {
            String::new()
        };
        Self {
            var_layout,
            named_graphs,
            named_graph_ids: None,
            union_default: cfg.union_default,
            now_lexical,
            active_default_graph: None,
            from_default,
            from_named,
            rows_seen: 0,
            work_ticks: 0,
            exists_evals: AtomicUsize::new(0),
            max_exists_evals: MAX_EXISTS_EVALS,
            exec_deadline: WallInstant::now() + MAX_EXEC_WALLCLOCK,
            ephemeral: EphemeralTermArena::new(),
            canon: CanonKeyArena::new(),
            decode_cache: DecodeL1Cache::new(),
            union_view: None,
            service_executor: cfg.service_executor.clone(),
            custom_fn: cfg.custom_fn.clone(),
            score_registry: cfg.score_registry.clone(),
            score_stats: cfg.score_stats_sink.clone(),
            analyze: None,
            active_limit_hint: None,
        }
    }

    #[inline]
    pub(crate) fn has_dataset(&self) -> bool {
        !self.from_default.is_empty() || !self.from_named.is_empty()
    }

    #[inline]
    pub(crate) fn graph_in_dataset(&self, gn: &NamedNode) -> bool {
        !self.has_dataset() || self.from_named.contains(gn)
    }

    pub(crate) fn effective_default<'b>(&'b self, graph: &'b GraphName) -> ConcreteGraph<'b> {
        match graph {
            GraphName::Default => {
                if let Some(gn) = &self.active_default_graph {
                    ConcreteGraph::Single(Some(gn))
                } else if self.has_dataset() {
                    if self.from_default.is_empty() {
                        ConcreteGraph::Empty
                    } else if self.from_default.len() == 1 {
                        ConcreteGraph::Single(Some(&self.from_default[0]))
                    } else {
                        ConcreteGraph::Complex
                    }
                } else if self.union_default {
                    ConcreteGraph::Complex
                } else {
                    ConcreteGraph::Single(None)
                }
            }
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                if self.graph_in_dataset(gn) {
                    ConcreteGraph::Single(Some(gn))
                } else {
                    ConcreteGraph::Empty
                }
            }
            GraphName::Variable(_) | GraphName::Enumerate { .. } => ConcreteGraph::Complex,
        }
    }
}

/// 每次 `next_row` 调用期在栈上借用的执行环境（零生命周期自引用）。
pub(crate) struct SlotEvalEnv<'a, G: Graph> {
    pub(crate) graph: &'a G,
    pub(crate) state: &'a mut SlotEnvState,
    pub(crate) embedding_index: Option<&'a crate::exec::physical::HnswIndexProvider>,
    pub(crate) knn_ann_cache: KnnAnnCache,
}

impl<'a, G: Graph> SlotEvalEnv<'a, G> {
    #[inline]
    pub(crate) fn row_checkpoint(&mut self) -> Result<(), ExprError> {
        let n = self.state.rows_seen.saturating_add(1);
        self.state.rows_seen = n;
        crate::exec::guard::check_records(n)?;
        if n & 1023 == 0 {
            let mut cancelled = false;
            crate::exec::guard::check(&mut cancelled)?;
            if !cancelled && WallInstant::now() > self.state.exec_deadline {
                return Err(ExprError::ResourceLimit(format!(
                    "查询超墙钟上限，服务端终止（MAX_EXEC_WALLCLOCK={:?}）",
                    MAX_EXEC_WALLCLOCK
                )));
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn tick_checkpoint(&mut self) -> Result<(), ExprError> {
        let n = self.state.work_ticks.wrapping_add(1);
        self.state.work_ticks = n;
        if n & 1023 == 0 {
            self.enumeration_checkpoint()?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn enumeration_checkpoint(&self) -> Result<(), ExprError> {
        let mut cancelled = false;
        crate::exec::guard::check(&mut cancelled)?;
        if !cancelled && WallInstant::now() > self.state.exec_deadline {
            return Err(ExprError::ResourceLimit(format!(
                "查询超墙钟上限，服务端终止（MAX_EXEC_WALLCLOCK={:?}）",
                MAX_EXEC_WALLCLOCK
            )));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn check_graph_error(&self) -> Result<(), ExprError> {
        if let Some(err) = self.graph.take_scan_error() {
            return Err(ExprError::Storage(err.to_string()));
        }
        Ok(())
    }

    /// 优先将常驻/常量 `Term` 解析为同快照存储 `TermId`（或 `#151` 内联标量），未入库则分配临时句柄。
    pub(crate) fn resolve_or_intern(&mut self, term: &Term) -> Result<SlotVal, ExprError> {
        if self.graph.supports_native_term_ids() {
            match self.graph.resolve_term_id(term) {
                ResolvedTermId::Found(id) => {
                    self.check_graph_error()?;
                    if is_dict_term_id(id) || SlotVal(id).is_inline() {
                        return Ok(SlotVal(id));
                    }
                }
                ResolvedTermId::NotFound => {
                    self.check_graph_error()?;
                    if let Some(inline_id) = encode_inline_term_id(term) {
                        return Ok(SlotVal(inline_id));
                    }
                    return self.state.ephemeral.intern(term);
                }
                ResolvedTermId::Unsupported => {
                    self.check_graph_error()?;
                }
            }
        } else if let Some(inline_id) = encode_inline_term_id(term) {
            return Ok(SlotVal(inline_id));
        }
        self.state.ephemeral.intern(term)
    }

    /// 将已绑定 [`SlotVal`] 解码还原为逻辑 [`Term`]（内联零存储查表、词典命中 L1 缓存或延迟解码）。
    pub(crate) fn decode_slot(&mut self, val: SlotVal) -> Result<Term, ExprError> {
        if val.is_unbound() {
            return Err(ExprError::Value("unbound slot".into()));
        }
        if val.is_ephemeral() {
            return self.state.ephemeral.get(val).cloned().ok_or_else(|| {
                ExprError::Storage(format!("dangling ephemeral slot {:#x}", val.0))
            });
        }
        if val.is_inline() {
            return decode_inline_term_id(val.0).map_err(|e| ExprError::Storage(e.to_string()));
        }
        if let Some(cached) = self.state.decode_cache.get(val.0) {
            return Ok(cached.clone());
        }
        let term = self
            .graph
            .decode_term_id(val.0)
            .map_err(ExprError::from_storage)?
            .ok_or_else(|| ExprError::Storage(format!("missing dictionary TermId {:#x}", val.0)))?;
        self.state.decode_cache.insert(val.0, term.clone())?;
        Ok(term)
    }

    /// 读取已绑定 [`SlotVal`] 为 [`Term`]（命中 L1 缓存则复用，未命中不写入 L1 缓存，供终态输出防峰值倍增）。
    pub(crate) fn decode_slot_uncached(&self, val: SlotVal) -> Result<Term, ExprError> {
        if val.is_unbound() {
            return Err(ExprError::Value("unbound slot".into()));
        }
        if val.is_ephemeral() {
            return self.state.ephemeral.get(val).cloned().ok_or_else(|| {
                ExprError::Storage(format!("dangling ephemeral slot {:#x}", val.0))
            });
        }
        if val.is_inline() {
            return decode_inline_term_id(val.0).map_err(|e| ExprError::Storage(e.to_string()));
        }
        if let Some(cached) = self.state.decode_cache.get(val.0) {
            return Ok(cached.clone());
        }
        self.graph
            .decode_term_id(val.0)
            .map_err(ExprError::from_storage)?
            .ok_or_else(|| ExprError::Storage(format!("missing dictionary TermId {:#x}", val.0)))
    }

    /// 求 [`CanonLangKey`]：无 `@lang` 语义的 ID 直接零成本走 `Direct(u64)`，避免不必要解码。
    pub(crate) fn canon_key(&mut self, val: SlotVal) -> Result<CanonLangKey, ExprError> {
        if !slot_val_needs_canon_lookup(val) {
            return Ok(CanonLangKey::Direct(val.0));
        }
        if let Some(cached) = self.state.canon.get_cached(val.0) {
            return Ok(cached);
        }
        let term = self.decode_slot(val)?;
        self.state.canon.intern_decoded(val.0, &term)
    }

    /// 枚举当前数据集范围内可达的命名图及其快照 `graph_id`（优先走原生列表以包含空命名图）。
    pub(crate) fn dataset_named_graph_ids(
        &mut self,
    ) -> Result<Option<Vec<(NamedNode, u64)>>, ExprError> {
        if !self.graph.supports_native_term_ids() {
            return Ok(None);
        }
        if self.state.named_graph_ids.is_none() {
            let Some(raw_ids) = self.graph.named_graph_ids() else {
                self.check_graph_error()?;
                return Ok(None);
            };
            self.check_graph_error()?;
            let mut pairs = Vec::with_capacity(raw_ids.len());
            for gid in raw_ids {
                let term = self.decode_slot(SlotVal(gid))?;
                if let Term::NamedNode(nn) = term {
                    pairs.push((nn, gid));
                }
            }
            self.state.named_graph_ids = Some(pairs);
        }
        let has_ds = self.state.has_dataset();
        let all = self
            .state
            .named_graph_ids
            .as_ref()
            .expect("populated above");
        let filtered: Vec<(NamedNode, u64)> = if has_ds {
            all.iter()
                .filter(|(gn, _)| self.state.from_named.contains(gn))
                .cloned()
                .collect()
        } else {
            all.clone()
        };
        Ok(Some(filtered))
    }

    /// 为需要旧 `ExecCtx` 的回退路径（`EXISTS`、自定义函数、`SERVICE`、属性路径、`Complex` 视图、向量/打分算子）
    /// 构造短生命周期栈上 [`ExecCtx`]，并在退出时写回 `rows_seen` 与 `union_view` 缓存。
    pub(crate) fn with_temp_exec_ctx<R>(
        &mut self,
        active_graph: &GraphName,
        f: impl FnOnce(&ExecCtx<'_, G>) -> R,
    ) -> R {
        let rows_cell = Cell::new(self.state.rows_seen);
        let union_rc = Rc::new(RefCell::new(self.state.union_view.take()));
        let knn_cache: KnnAnnCache = Rc::clone(&self.knn_ann_cache);
        let out = {
            let ctx = ExecCtx {
                graph: self.graph,
                named_graphs: &self.state.named_graphs,
                service_executor: self.state.service_executor.as_deref(),
                union_default: self.state.union_default,
                now_lexical: self.state.now_lexical.clone(),
                active_graph: active_graph.clone(),
                active_default_graph: self.state.active_default_graph.clone(),
                from_default: self.state.from_default.clone(),
                from_named: self.state.from_named.clone(),
                rows_seen: &rows_cell,
                exists_evals: &self.state.exists_evals,
                max_exists_evals: self.state.max_exists_evals,
                exec_deadline: self.state.exec_deadline,
                union_view: Rc::clone(&union_rc),
                knn_ann_cache: knn_cache,
                custom_fn: self.state.custom_fn.as_deref(),
                embedding_index: self.embedding_index,
                score_registry: self.state.score_registry.as_deref(),
                score_stats: self.state.score_stats.as_deref(),
            };
            f(&ctx)
        };
        self.state.rows_seen = rows_cell.get();
        self.state.union_view = union_rc.borrow_mut().take();
        out
    }

    /// 将指定变量的槽位切片物化为最小 `Bindings`（供回退求值与 `EXISTS` 相关变量透传）。
    pub(crate) fn decode_vars_to_bindings(
        &mut self,
        row: &SlotRow,
        vars: &[usize],
    ) -> Result<Bindings, ExprError> {
        let mut out = HashMap::with_capacity(vars.len());
        let var_names = self.state.var_layout.vars().to_vec();
        for &slot in vars {
            let val = row.get(slot);
            if !val.is_unbound() {
                if let Some(name) = var_names.get(slot) {
                    let term = self.decode_slot(val)?;
                    out.insert(name.clone(), term);
                }
            }
        }
        Ok(out)
    }

    /// 将整行非 unbound 槽位解码为 `Bindings`（仅用于需要全行可见性的 `EXISTS` 相关性/bridge 边界）。
    pub(crate) fn decode_row_to_bindings(&mut self, row: &SlotRow) -> Result<Bindings, ExprError> {
        let var_names = self.state.var_layout.vars().to_vec();
        let mut out = HashMap::with_capacity(row.len());
        for (slot, val) in row.as_slice().iter().copied().enumerate() {
            if !val.is_unbound() {
                if let Some(name) = var_names.get(slot) {
                    let term = self.decode_slot(val)?;
                    out.insert(name.clone(), term);
                }
            }
        }
        Ok(out)
    }
}
