//! SRL 规则集求值 ProofPath 与守卫摘要（Issue #95）
//!
//! 职责：为 `eval_ruleset_with_proofs` 提供有界、抗环的推导记录与证明树构建，
//! 同步承载 `FILTER` / 事件演算时态（`ec_temporal`）/ `GROUP` 聚合及 `NOT [GROUND]` 负向守卫摘要。

use rena_rdf::term::Term;
use std::collections::{HashMap, HashSet};

use super::ast::{
    AggAssign, AggExpr, BodyBasicElt, Expr, GNode, Pred, ReifierId, TriplePat, Verb, RDF_TYPE,
};
use super::eval::{Solution, SrlGraph, SrlRunStats, SrlTriple};
use crate::ec::vocab::{FN_HAPPENED_BEFORE, FN_HOLDS_AT, FN_INTERVAL_OVERLAP};

type MaterializedDerivationParts = (
    Vec<(String, Term)>,
    Vec<SrlNegativeGuard>,
    Vec<SrlGuardCheck>,
);

/// SRL 证明采集与递归构建预算
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SrlProofLimits {
    /// 最多记录多少条首次推导结论（超出后继续正常派生，仅置 `proof_truncated = true`）
    pub max_proof_steps: usize,
    /// `build_proof_path` 向下追溯的最大层数
    pub max_proof_depth: usize,
}

impl Default for SrlProofLimits {
    fn default() -> Self {
        Self {
            max_proof_steps: 10_000,
            max_proof_depth: 32,
        }
    }
}

/// SRL `NOT [GROUND] { ... }` 负向守卫满足摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrlNegativeGuard {
    pub ground_only: bool,
    pub description: String,
}

/// SRL `FILTER` / Event Calculus 时态 / `GROUP` 聚合守卫检查摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrlGuardCheck {
    /// `"ec_temporal"`、`"filter"` 或 `"group"`
    pub kind: String,
    pub expression: String,
    pub satisfied: bool,
}

/// 单条 SRL 首次推导记录
#[derive(Debug, Clone, PartialEq)]
pub struct SrlDerivationRecord {
    pub conclusion: SrlTriple,
    pub rule_index: Option<usize>,
    pub rule_id: Option<String>,
    pub stratum: usize,
    pub round: u32,
    pub is_data_block: bool,
    pub bindings: Vec<(String, Term)>,
    pub positive_premises: Vec<SrlTriple>,
    pub negative_guards: Vec<SrlNegativeGuard>,
    pub filter_guards: Vec<SrlGuardCheck>,
}

/// 有界递归推导证明树节点（ProofPath）
#[derive(Debug, Clone, PartialEq)]
pub enum SrlProofNode {
    Asserted {
        triple: SrlTriple,
    },
    DataBlock {
        triple: SrlTriple,
    },
    Derived {
        triple: SrlTriple,
        rule_index: Option<usize>,
        rule_id: Option<String>,
        stratum: usize,
        round: u32,
        bindings: Vec<(String, Term)>,
        premises: Vec<SrlProofNode>,
        negative_guards: Vec<SrlNegativeGuard>,
        filter_guards: Vec<SrlGuardCheck>,
    },
    CycleRef {
        triple: SrlTriple,
    },
    DepthTruncated {
        triple: SrlTriple,
    },
    RecordMissing {
        triple: SrlTriple,
    },
}

/// `eval_ruleset_with_proofs` 返回结果
#[derive(Debug, Clone)]
pub struct SrlEvalWithProofsResult {
    pub derived: SrlGraph,
    pub stats: SrlRunStats,
    pub derivations: HashMap<SrlTriple, SrlDerivationRecord>,
    pub proof_truncated: bool,
}

/// 根据基图 `base` 与首次推导记录表 `derivations` 构建有界、抗环证明树
pub fn build_proof_path(
    target: &SrlTriple,
    base: &SrlGraph,
    derivations: &HashMap<SrlTriple, SrlDerivationRecord>,
    max_depth: usize,
) -> SrlProofNode {
    let mut visiting = HashSet::new();
    build_proof_inner(target, base, derivations, max_depth, 0, &mut visiting)
}

fn build_proof_inner(
    target: &SrlTriple,
    base: &SrlGraph,
    derivations: &HashMap<SrlTriple, SrlDerivationRecord>,
    max_depth: usize,
    depth: usize,
    visiting: &mut HashSet<SrlTriple>,
) -> SrlProofNode {
    if visiting.contains(target) {
        return SrlProofNode::CycleRef {
            triple: target.clone(),
        };
    }
    if base.contains(target) && !derivations.contains_key(target) {
        return SrlProofNode::Asserted {
            triple: target.clone(),
        };
    }
    let Some(rec) = derivations.get(target) else {
        return SrlProofNode::RecordMissing {
            triple: target.clone(),
        };
    };
    if rec.is_data_block {
        return SrlProofNode::DataBlock {
            triple: target.clone(),
        };
    }
    if depth >= max_depth {
        return SrlProofNode::DepthTruncated {
            triple: target.clone(),
        };
    }
    visiting.insert(target.clone());
    let premises = rec
        .positive_premises
        .iter()
        .map(|p| build_proof_inner(p, base, derivations, max_depth, depth + 1, visiting))
        .collect();
    visiting.remove(target);
    SrlProofNode::Derived {
        triple: rec.conclusion.clone(),
        rule_index: rec.rule_index,
        rule_id: rec.rule_id.clone(),
        stratum: rec.stratum,
        round: rec.round,
        bindings: rec.bindings.clone(),
        premises,
        negative_guards: rec.negative_guards.clone(),
        filter_guards: rec.filter_guards.clone(),
    }
}

/// 判断表达式是否调用了 Event Calculus 时态内置函数
pub(crate) fn expr_uses_ec_fn(expr: &Expr) -> bool {
    match expr {
        Expr::Call(iri, args) => {
            matches!(
                iri.0.as_str(),
                FN_HOLDS_AT | FN_HAPPENED_BEFORE | FN_INTERVAL_OVERLAP
            ) || args.iter().any(expr_uses_ec_fn)
        }
        Expr::TripleTerm(tt) => {
            expr_uses_ec_fn(&tt.s) || expr_uses_ec_fn(&tt.p) || expr_uses_ec_fn(&tt.o)
        }
        Expr::Or(a, b)
        | Expr::And(a, b)
        | Expr::Eq(a, b)
        | Expr::Ne(a, b)
        | Expr::Lt(a, b)
        | Expr::Gt(a, b)
        | Expr::Le(a, b)
        | Expr::Ge(a, b)
        | Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b) => expr_uses_ec_fn(a) || expr_uses_ec_fn(b),
        Expr::In { expr, list, .. } => expr_uses_ec_fn(expr) || list.iter().any(expr_uses_ec_fn),
        Expr::Neg(a) | Expr::Pos(a) | Expr::Not(a) => expr_uses_ec_fn(a),
        Expr::Builtin(_, args) => args.iter().any(expr_uses_ec_fn),
        Expr::Var(_) | Expr::Iri(_) | Expr::Literal(_) => false,
    }
}

fn format_term(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => format!("<{}>", n.0),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => {
            if let Some(lang) = &l.lang {
                if let Some(dir) = &l.dir {
                    format!("{:?}@{}--{}", l.lexical, lang, dir.as_str())
                } else {
                    format!("{:?}@{}", l.lexical, lang)
                }
            } else if let Some(dt) = &l.datatype {
                format!("{:?}^^<{}>", l.lexical, dt.0)
            } else {
                format!("{:?}", l.lexical)
            }
        }
        Term::Triple(tt) => format!(
            "<<( {} <{}> {} )>>",
            format_term(tt.s()),
            tt.p.0,
            format_term(tt.o())
        ),
    }
}

/// 结合当前绑定映射渲染表达式，便于 ProofPath 直接呈现具体实参值
pub(crate) fn format_expr_with_bindings(expr: &Expr, sol: &Solution) -> String {
    match expr {
        Expr::Var(v) => match sol.get(v) {
            Some(t) => format!("?{v}={}", format_term(t)),
            None => format!("?{v}"),
        },
        Expr::Iri(n) => format!("<{}>", n.0),
        Expr::Literal(l) => format_term(&Term::Literal(l.clone())),
        Expr::TripleTerm(tt) => format!(
            "<<( {} {} {} )>>",
            format_expr_with_bindings(&tt.s, sol),
            format_expr_with_bindings(&tt.p, sol),
            format_expr_with_bindings(&tt.o, sol)
        ),
        Expr::Or(a, b) => format!(
            "({} || {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::And(a, b) => format!(
            "({} && {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Eq(a, b) => format!(
            "({} = {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Ne(a, b) => format!(
            "({} != {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Lt(a, b) => format!(
            "({} < {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Gt(a, b) => format!(
            "({} > {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Le(a, b) => format!(
            "({} <= {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Ge(a, b) => format!(
            "({} >= {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Add(a, b) => format!(
            "({} + {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Sub(a, b) => format!(
            "({} - {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Mul(a, b) => format!(
            "({} * {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Div(a, b) => format!(
            "({} / {})",
            format_expr_with_bindings(a, sol),
            format_expr_with_bindings(b, sol)
        ),
        Expr::Neg(a) => format!("-({})", format_expr_with_bindings(a, sol)),
        Expr::Pos(a) => format!("+({})", format_expr_with_bindings(a, sol)),
        Expr::Not(a) => format!("!({})", format_expr_with_bindings(a, sol)),
        Expr::In {
            negated,
            expr,
            list,
        } => {
            let items: Vec<String> = list
                .iter()
                .map(|x| format_expr_with_bindings(x, sol))
                .collect();
            format!(
                "{} {} ({})",
                format_expr_with_bindings(expr, sol),
                if *negated { "NOT IN" } else { "IN" },
                items.join(", ")
            )
        }
        Expr::Builtin(name, args) => {
            let formatted: Vec<String> = args
                .iter()
                .map(|x| format_expr_with_bindings(x, sol))
                .collect();
            format!("{name}({})", formatted.join(", "))
        }
        Expr::Call(iri, args) => {
            let formatted: Vec<String> = args
                .iter()
                .map(|x| format_expr_with_bindings(x, sol))
                .collect();
            format!("<{}>({})", iri.0, formatted.join(", "))
        }
    }
}

fn format_gnode_with_bindings(node: &GNode, sol: &Solution) -> String {
    match node {
        GNode::Var(v) => match sol.get(v) {
            Some(t) => format!("?{v}={}", format_term(t)),
            None => format!("?{v}"),
        },
        GNode::Iri(i) => format!("<{}>", i.0),
        GNode::Literal(l) => format_term(&Term::Literal(l.clone())),
        GNode::BNode(l) => format!("_:{l}"),
        GNode::Nil => "()".to_string(),
        GNode::Collection(ms) => {
            let xs: Vec<String> = ms
                .iter()
                .map(|m| format_gnode_with_bindings(m, sol))
                .collect();
            format!("( {} )", xs.join(" "))
        }
        GNode::BNodePlist(_) => "[ ... ]".to_string(),
        GNode::TripleTerm(tt) => {
            let p = match &tt.p {
                Verb::Iri(i) => format!("<{}>", i.0),
                Verb::A => format!("<{RDF_TYPE}>"),
                Verb::Var(v) => match sol.get(v) {
                    Some(t) => format!("?{v}={}", format_term(t)),
                    None => format!("?{v}"),
                },
            };
            format!(
                "<<( {} {} {} )>>",
                format_gnode_with_bindings(&tt.s, sol),
                p,
                format_gnode_with_bindings(&tt.o, sol)
            )
        }
        GNode::Reified(r) => {
            let p = match &r.pred {
                Verb::Iri(i) => format!("<{}>", i.0),
                Verb::A => format!("<{RDF_TYPE}>"),
                Verb::Var(v) => match sol.get(v) {
                    Some(t) => format!("?{v}={}", format_term(t)),
                    None => format!("?{v}"),
                },
            };
            let rid = match &r.reifier {
                None => "~".to_string(),
                Some(ReifierId::Var(v)) => format!("~?{v}"),
                Some(ReifierId::Iri(i)) => format!("~<{}>", i.0),
                Some(ReifierId::BNode(l)) => format!("~_:{l}"),
            };
            format!(
                "<< {} {} {} {} >>",
                format_gnode_with_bindings(&r.s, sol),
                p,
                format_gnode_with_bindings(&r.o, sol),
                rid
            )
        }
    }
}

fn format_triple_pat_with_bindings(tp: &TriplePat, sol: &Solution) -> String {
    let p = match &tp.pred {
        Pred::Iri(i) => format!("<{}>", i.0),
        Pred::A => format!("<{RDF_TYPE}>"),
        Pred::Var(v) => match sol.get(v) {
            Some(t) => format!("?{v}={}", format_term(t)),
            None => format!("?{v}"),
        },
        Pred::Path(_) => "<path>".to_string(),
    };
    format!(
        "{} {} {}",
        format_gnode_with_bindings(&tp.s, sol),
        p,
        format_gnode_with_bindings(&tp.o, sol)
    )
}

/// 渲染已满足的 `NOT [GROUND] { ... }` 守卫条件摘要
pub(crate) fn format_not_guard(ground_only: bool, body: &[BodyBasicElt], sol: &Solution) -> String {
    let parts: Vec<String> = body
        .iter()
        .map(|elt| match elt {
            BodyBasicElt::Triples(ts) => ts
                .iter()
                .map(|t| format_triple_pat_with_bindings(t, sol))
                .collect::<Vec<_>>()
                .join(" . "),
            BodyBasicElt::Filter(e) => format!("FILTER({})", format_expr_with_bindings(e, sol)),
        })
        .collect();
    let kw = if ground_only { "NOT GROUND" } else { "NOT" };
    format!("{kw} {{ {} }}", parts.join(" . "))
}

/// 渲染已满足的 `GROUP [BY ...] { ... } [ ... ]` 聚合守卫摘要
pub(crate) fn format_group_guard(keys: &[String], aggs: &[AggAssign], sol: &Solution) -> String {
    let by_part = if keys.is_empty() {
        String::new()
    } else {
        let ks: Vec<String> = keys
            .iter()
            .map(|k| match sol.get(k) {
                Some(t) => format!("?{k}={}", format_term(t)),
                None => format!("?{k}"),
            })
            .collect();
        format!("BY {} ", ks.join(" "))
    };
    let agg_parts: Vec<String> = aggs
        .iter()
        .map(|a| {
            let rhs = match &a.agg {
                AggExpr::Count { distinct, arg } => {
                    let d = if *distinct { "DISTINCT " } else { "" };
                    let x = match arg {
                        None => "*".to_string(),
                        Some(v) => format!("?{v}"),
                    };
                    format!("COUNT({d}{x})")
                }
                AggExpr::Sum { var } => format!("SUM(?{var})"),
                AggExpr::Min { var } => format!("MIN(?{var})"),
                AggExpr::Max { var } => format!("MAX(?{var})"),
            };
            match sol.get(&a.var) {
                Some(t) => format!("?{} := {rhs}={}", a.var, format_term(t)),
                None => format!("?{} := {rhs}", a.var),
            }
        })
        .collect();
    format!("GROUP {by_part}{{ ... }} [ {} ]", agg_parts.join(", "))
}

// ============================================================================
// Issue #152 `T-07`：紧凑证明存储（`SrlProofStore` + `CompactDerivation`）
// ============================================================================

/// 惰性负向守卫摘要：仅存模板索引与相关变量槽位快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyNegGuard {
    pub ground_only: bool,
    pub body_idx: u32,
    pub rule_idx: u16,
    pub var_vals: Vec<(u16, crate::srl::id_graph::SrlId)>,
}

/// 惰性 FILTER / ec_temporal / GROUP 守卫摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyFilterGuard {
    Deferred {
        is_ec: bool,
        expr_idx: u32,
        rule_idx: u16,
        assign_var: Option<String>,
        var_vals: Vec<(u16, crate::srl::id_graph::SrlId)>,
        satisfied: bool,
    },
    Preformatted(SrlGuardCheck),
}

/// 紧凑 SRL 首次推导记录（仅存 u32 fact_idx 与 u32 term slot）
#[derive(Debug, Clone)]
pub struct CompactDerivation {
    pub conclusion_fact_idx: u32,
    pub rule_index: Option<u16>,
    pub stratum: u16,
    pub round: u32,
    pub is_data_block: bool,
    pub bindings: Vec<(u16, crate::srl::id_graph::SrlId)>,
    pub positive_premises: Vec<u32>,
    pub negative_guards: Vec<LazyNegGuard>,
    pub filter_guards: Vec<LazyFilterGuard>,
}

/// SRL 紧凑证明仓库：仅在生成 `SrlDerivationRecord` 或 `SrlProofNode` 时懒格式化文本与解密 Term
#[derive(Debug, Clone, Default)]
pub struct SrlProofStore {
    pub rule_ids: Vec<Option<String>>,
    pub rule_var_names: Vec<Vec<String>>,
    pub neg_bodies: Vec<Vec<BodyBasicElt>>,
    pub filter_exprs: Vec<Expr>,
    pub records: Vec<CompactDerivation>,
    pub by_fact: HashMap<u32, usize>,
}

impl SrlProofStore {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn contains_fact(&self, fact_idx: u32) -> bool {
        self.by_fact.contains_key(&fact_idx)
    }

    pub fn insert(&mut self, rec: CompactDerivation) -> bool {
        if self.by_fact.contains_key(&rec.conclusion_fact_idx) {
            return false;
        }
        let pos = self.records.len();
        self.by_fact.insert(rec.conclusion_fact_idx, pos);
        self.records.push(rec);
        true
    }

    pub fn remove_fact(&mut self, fact_idx: u32) -> bool {
        self.by_fact.remove(&fact_idx).is_some()
    }

    pub fn get_fact(&self, fact_idx: u32) -> Option<&CompactDerivation> {
        let &pos = self.by_fact.get(&fact_idx)?;
        self.records.get(pos)
    }

    pub fn rule_var_names(&self, ri: u16) -> &[String] {
        self.rule_var_names
            .get(ri as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn rule_id(&self, ri: u16) -> Option<&str> {
        self.rule_ids.get(ri as usize).and_then(|o| o.as_deref())
    }

    pub fn register_neg_body(&mut self, body: Vec<BodyBasicElt>) -> u32 {
        let id = self.neg_bodies.len() as u32;
        self.neg_bodies.push(body);
        id
    }

    pub fn register_expr(&mut self, expr: Expr) -> u32 {
        let id = self.filter_exprs.len() as u32;
        self.filter_exprs.push(expr);
        id
    }

    fn decode_subset_sol(
        &self,
        rule_idx: u16,
        pairs: &[(u16, crate::srl::id_graph::SrlId)],
        interner: &mut crate::srl::id_graph::SrlTermInterner,
        graph: Option<&dyn rena_storage::Graph>,
    ) -> Result<Solution, crate::error::ReasonerError> {
        let mut sol = Solution::with_capacity(pairs.len());
        let names = self
            .rule_var_names
            .get(rule_idx as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for &(slot, tid) in pairs {
            if let Some(name) = names.get(slot as usize) {
                let term = interner.clone_term(tid, graph)?;
                sol.insert(name.clone(), term);
            }
        }
        Ok(sol)
    }

    pub fn materialize_guards_for_record(
        &self,
        rec: &CompactDerivation,
        interner: &mut crate::srl::id_graph::SrlTermInterner,
        graph: Option<&dyn rena_storage::Graph>,
    ) -> Result<(Vec<SrlNegativeGuard>, Vec<SrlGuardCheck>), crate::error::ReasonerError> {
        if rec.negative_guards.is_empty() && rec.filter_guards.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let mut negative_guards = Vec::with_capacity(rec.negative_guards.len());
        for ng in &rec.negative_guards {
            let sol = self.decode_subset_sol(ng.rule_idx, &ng.var_vals, interner, graph)?;
            negative_guards.push(SrlNegativeGuard {
                ground_only: ng.ground_only,
                description: format_not_guard(
                    ng.ground_only,
                    &self.neg_bodies[ng.body_idx as usize],
                    &sol,
                ),
            });
        }

        let mut filter_guards = Vec::with_capacity(rec.filter_guards.len());
        for fg in &rec.filter_guards {
            match fg {
                LazyFilterGuard::Preformatted(g) => filter_guards.push(g.clone()),
                LazyFilterGuard::Deferred {
                    is_ec,
                    expr_idx,
                    rule_idx,
                    assign_var,
                    var_vals,
                    satisfied,
                } => {
                    let sol = self.decode_subset_sol(*rule_idx, var_vals, interner, graph)?;
                    let expr_str =
                        format_expr_with_bindings(&self.filter_exprs[*expr_idx as usize], &sol);
                    let expression = if let Some(v) = assign_var {
                        format!("SET ?{v} := {expr_str}")
                    } else {
                        expr_str
                    };
                    filter_guards.push(SrlGuardCheck {
                        kind: if *is_ec { "ec_temporal" } else { "filter" }.to_string(),
                        expression,
                        satisfied: *satisfied,
                    });
                }
            }
        }

        Ok((negative_guards, filter_guards))
    }

    fn materialize_record_components(
        &self,
        rec: &CompactDerivation,
        interner: &mut crate::srl::id_graph::SrlTermInterner,
        graph: Option<&dyn rena_storage::Graph>,
    ) -> Result<MaterializedDerivationParts, crate::error::ReasonerError> {
        let bindings = if let Some(ri) = rec.rule_index {
            let names = self.rule_var_names(ri);
            let mut out = Vec::with_capacity(rec.bindings.len());
            for &(slot, tid) in &rec.bindings {
                let term = interner.clone_term(tid, graph)?;
                out.push((names[slot as usize].clone(), term));
            }
            out
        } else {
            Vec::new()
        };

        let (negative_guards, filter_guards) =
            self.materialize_guards_for_record(rec, interner, graph)?;

        Ok((bindings, negative_guards, filter_guards))
    }

    /// 懒展开并物化完整 `HashMap<SrlTriple, SrlDerivationRecord>`（保持旧 API 完全兼容）
    pub fn materialize_all(
        &self,
        id_graph: &crate::srl::id_graph::SrlIdGraph,
        interner: &mut crate::srl::id_graph::SrlTermInterner,
        graph: Option<&dyn rena_storage::Graph>,
    ) -> Result<HashMap<SrlTriple, SrlDerivationRecord>, crate::error::ReasonerError> {
        let mut out = HashMap::with_capacity(self.by_fact.len());
        for (&fact_idx, &pos) in &self.by_fact {
            let rec = &self.records[pos];
            let conclusion = interner.resolve_triple(id_graph.triple(fact_idx), graph)?;
            let mut positive_premises = Vec::with_capacity(rec.positive_premises.len());
            for &p_idx in &rec.positive_premises {
                positive_premises.push(interner.resolve_triple(id_graph.triple(p_idx), graph)?);
            }
            let (bindings, negative_guards, filter_guards) =
                self.materialize_record_components(rec, interner, graph)?;
            let rule_id = rec
                .rule_index
                .and_then(|ri| self.rule_ids.get(ri as usize).and_then(|o| o.clone()));
            out.insert(
                conclusion.clone(),
                SrlDerivationRecord {
                    conclusion,
                    rule_index: rec.rule_index.map(usize::from),
                    rule_id,
                    stratum: usize::from(rec.stratum),
                    round: rec.round,
                    is_data_block: rec.is_data_block,
                    bindings,
                    positive_premises,
                    negative_guards,
                    filter_guards,
                },
            );
        }
        Ok(out)
    }

    /// 按需构造单条目标的 `SrlProofNode`，仅对访问到的子树解密 Term 与格式化守卫文本
    pub fn build_proof_node_for_fact(
        &self,
        fact_idx: u32,
        id_graph: &crate::srl::id_graph::SrlIdGraph,
        interner: &mut crate::srl::id_graph::SrlTermInterner,
        graph: Option<&dyn rena_storage::Graph>,
        max_depth: usize,
    ) -> Result<SrlProofNode, crate::error::ReasonerError> {
        let mut visiting = HashSet::new();
        self.build_proof_inner_id(
            fact_idx,
            id_graph,
            interner,
            graph,
            max_depth,
            0,
            &mut visiting,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_proof_inner_id(
        &self,
        fact_idx: u32,
        id_graph: &crate::srl::id_graph::SrlIdGraph,
        interner: &mut crate::srl::id_graph::SrlTermInterner,
        graph: Option<&dyn rena_storage::Graph>,
        max_depth: usize,
        depth: usize,
        visiting: &mut HashSet<u32>,
    ) -> Result<SrlProofNode, crate::error::ReasonerError> {
        let triple = interner.resolve_triple(id_graph.triple(fact_idx), graph)?;
        if visiting.contains(&fact_idx) {
            return Ok(SrlProofNode::CycleRef { triple });
        }
        if id_graph.is_ground_idx(fact_idx) && !self.contains_fact(fact_idx) {
            return Ok(SrlProofNode::Asserted { triple });
        }
        let Some(rec) = self.get_fact(fact_idx) else {
            return Ok(SrlProofNode::RecordMissing { triple });
        };
        if rec.is_data_block {
            return Ok(SrlProofNode::DataBlock { triple });
        }
        if depth >= max_depth {
            return Ok(SrlProofNode::DepthTruncated { triple });
        }
        visiting.insert(fact_idx);
        let mut premises = Vec::with_capacity(rec.positive_premises.len());
        for &p_idx in &rec.positive_premises {
            premises.push(self.build_proof_inner_id(
                p_idx,
                id_graph,
                interner,
                graph,
                max_depth,
                depth + 1,
                visiting,
            )?);
        }
        visiting.remove(&fact_idx);
        let (bindings, negative_guards, filter_guards) =
            self.materialize_record_components(rec, interner, graph)?;
        let rule_id = rec
            .rule_index
            .and_then(|ri| self.rule_ids.get(ri as usize).and_then(|o| o.clone()));
        Ok(SrlProofNode::Derived {
            triple,
            rule_index: rec.rule_index.map(usize::from),
            rule_id,
            stratum: usize::from(rec.stratum),
            round: rec.round,
            bindings,
            premises,
            negative_guards,
            filter_guards,
        })
    }
}
