//! SRL 求值器（批 S2 + Issue #152 `T-01..T-04`, `T-07`）
//!
//! Public entrypoints `eval_ruleset`, `eval_ruleset_full`, `eval_ruleset_with_proofs`
//! preserve exact W3C SPARQL 1.2 RL semantics and delegate graph pattern execution &
//! Gauss-Seidel Semi-Naive closure to the compact `SrlId` integer kernel (`id_eval`).

use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_rdf::value_cmp::{compare_numeric_lex, ebv_numeric, is_numeric_family};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::ast::{
    AnnPat, DataTriple, Expr, GNode, Pred, PredObjects, ReifierId, SrlBlock, SrlRuleSet,
    TmplTriple, Verb, RDF_TYPE,
};
use super::depgraph::Stratum;
use super::proof::{SrlEvalWithProofsResult, SrlProofLimits};
use crate::engine::MaterializeLimits;
use crate::error::ReasonerError;

const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

/// SRL 三元组（求值期内存形态：单图语义，无图维度——谓语恒 IRI，与 Quad 同构）
pub type SrlTriple = (Term, NamedNode, Term);

/// 解映射（变量名 → RDF 项；变量名不含 `?` 前缀，与 AST `GNode::Var` 一致）
pub type Solution = HashMap<String, Term>;

/// SRL 表达式函数求值委托（ADR-S2-2 注入点）
pub trait SrlFnEvaluator: Send + Sync {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        let _ = args;
        Err(ReasonerError::Unsupported(format!(
            "SRL 表达式函数委托未装配（SrlFnEvaluator 默认 Unsupported，ADR-S2-2 桥装配点）：{name}"
        )))
    }
}

/// 求值期图存储（公开 API 兼容层：集合成员判定与线性遍历）
#[derive(Debug, Clone, Default)]
pub struct SrlGraph {
    all: Vec<SrlTriple>,
    set: HashSet<SrlTriple>,
}

impl SrlGraph {
    pub fn from_triples(ts: impl IntoIterator<Item = SrlTriple>) -> Self {
        let mut g = Self::default();
        for t in ts {
            g.insert(t);
        }
        g
    }

    pub fn insert(&mut self, t: SrlTriple) -> bool {
        if !self.set.insert(t.clone()) {
            return false;
        }
        self.all.push(t);
        true
    }

    pub fn contains(&self, t: &SrlTriple) -> bool {
        self.set.contains(t)
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &SrlTriple> {
        self.all.iter()
    }
}

/// 求值运行统计
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SrlRunStats {
    pub rounds: u32,
}

/// 求值期上下文（一次 eval_ruleset 一份）
pub(super) struct EvalCx<'a> {
    pub(super) fne: &'a dyn SrlFnEvaluator,
    pub(super) now: Term,
    pub(super) bnode_serial: u64,
}

impl EvalCx<'_> {
    pub(super) fn fresh_bnode(&mut self) -> Term {
        self.bnode_serial += 1;
        Term::BlankNode(format!("_srl:h{}", self.bnode_serial))
    }
}

/// 表达式求值结果：值 | 错误
pub(super) enum Ev {
    V(Term),
    Err,
}

/// EBV（SPARQL §17.2.2）
pub(super) fn ebv(t: &Term) -> Option<bool> {
    let Term::Literal(l) = t else { return None };
    match &l.datatype {
        Some(dt) if dt.0 == XSD_BOOLEAN => match l.lexical.as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        None => Some(!l.lexical.is_empty()),
        Some(dt) if is_numeric_family(&dt.0) => ebv_numeric(&dt.0, &l.lexical),
        _ => None,
    }
}

fn bool_term(v: bool) -> Term {
    Term::Literal(Literal {
        lexical: if v { "true" } else { "false" }.to_string(),
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

fn ev_and(l: Ev, r: impl FnOnce() -> Result<Ev, ReasonerError>) -> Result<Ev, ReasonerError> {
    let lv = match l {
        Ev::V(t) => ebv(&t),
        Ev::Err => None,
    };
    if lv == Some(false) {
        return Ok(Ev::V(bool_term(false)));
    }
    let rv = match r()? {
        Ev::V(t) => ebv(&t),
        Ev::Err => None,
    };
    Ok(match (lv, rv) {
        (Some(true), Some(true)) => Ev::V(bool_term(true)),
        (_, Some(false)) => Ev::V(bool_term(false)),
        _ => Ev::Err,
    })
}

fn ev_or(l: Ev, r: impl FnOnce() -> Result<Ev, ReasonerError>) -> Result<Ev, ReasonerError> {
    let lv = match l {
        Ev::V(t) => ebv(&t),
        Ev::Err => None,
    };
    if lv == Some(true) {
        return Ok(Ev::V(bool_term(true)));
    }
    let rv = match r()? {
        Ev::V(t) => ebv(&t),
        Ev::Err => None,
    };
    Ok(match (lv, rv) {
        (_, Some(true)) => Ev::V(bool_term(true)),
        (Some(false), Some(false)) => Ev::V(bool_term(false)),
        _ => Ev::Err,
    })
}

/// 抽象环境驱动的 SPARQL-RL 表达式求值：同时供 `Solution` 与整数槽位 `SmallSlots` 零重复复用
pub(super) fn eval_expr_with(
    e: &Expr,
    lookup: &mut dyn FnMut(&str) -> Result<Option<Term>, ReasonerError>,
    cx: &mut EvalCx,
) -> Result<Ev, ReasonerError> {
    Ok(match e {
        Expr::Var(v) => match lookup(v)? {
            Some(t) => Ev::V(t),
            None => {
                return Err(ReasonerError::SrlWellformed(format!(
                    "表达式变量 ?{v} 未在解映射中绑定（良构性保证被破坏）"
                )))
            }
        },
        Expr::Iri(n) => Ev::V(Term::NamedNode(n.clone())),
        Expr::Literal(l) => Ev::V(Term::Literal(l.clone())),
        Expr::TripleTerm(tt) => {
            match eval_args_with(&[tt.s.clone(), tt.p.clone(), tt.o.clone()], lookup, cx)? {
                Some(a) => call_fn(cx, "TRIPLE", a)?,
                None => Ev::Err,
            }
        }
        Expr::And(a, b) => {
            let l = eval_expr_with(a, lookup, cx)?;
            ev_and(l, || eval_expr_with(b, lookup, cx))?
        }
        Expr::Or(a, b) => {
            let l = eval_expr_with(a, lookup, cx)?;
            ev_or(l, || eval_expr_with(b, lookup, cx))?
        }
        Expr::Not(a) => match eval_expr_with(a, lookup, cx)? {
            Ev::Err => Ev::Err,
            Ev::V(t) => match ebv(&t) {
                Some(v) => Ev::V(bool_term(!v)),
                None => Ev::Err,
            },
        },
        Expr::Eq(a, b) => binop_with(cx, lookup, "equals", a, b)?,
        Expr::Ne(a, b) => binop_with(cx, lookup, "not-equals", a, b)?,
        Expr::Lt(a, b) => binop_with(cx, lookup, "less-than", a, b)?,
        Expr::Gt(a, b) => binop_with(cx, lookup, "greater-than", a, b)?,
        Expr::Le(a, b) => binop_with(cx, lookup, "less-than-or-equal", a, b)?,
        Expr::Ge(a, b) => binop_with(cx, lookup, "greater-than-or-equal", a, b)?,
        Expr::Add(a, b) => binop_with(cx, lookup, "plus", a, b)?,
        Expr::Sub(a, b) => binop_with(cx, lookup, "subtract", a, b)?,
        Expr::Mul(a, b) => binop_with(cx, lookup, "multiply", a, b)?,
        Expr::Div(a, b) => binop_with(cx, lookup, "divide", a, b)?,
        Expr::Neg(a) => unop_with(cx, lookup, "unary-minus", a)?,
        Expr::Pos(a) => unop_with(cx, lookup, "unary-plus", a)?,
        Expr::In {
            negated,
            expr,
            list,
        } => {
            let x = match eval_expr_with(expr, lookup, cx)? {
                Ev::V(t) => t,
                Ev::Err => return Ok(Ev::Err),
            };
            let mut saw_error = false;
            let mut found = false;
            for item in list {
                let Ev::V(y) = eval_expr_with(item, lookup, cx)? else {
                    saw_error = true;
                    continue;
                };
                match cx.fne.eval_fn("equals", vec![Some(x.clone()), Some(y)])? {
                    Some(t) if ebv(&t) == Some(true) => {
                        found = true;
                        break;
                    }
                    Some(_) => {}
                    None => saw_error = true,
                }
            }
            if found {
                Ev::V(bool_term(!negated))
            } else if saw_error {
                Ev::Err
            } else {
                Ev::V(bool_term(*negated))
            }
        }
        Expr::Builtin(name, args) => match *name {
            "IF" => match eval_expr_with(&args[0], lookup, cx)? {
                Ev::Err => Ev::Err,
                Ev::V(c) => match ebv(&c) {
                    Some(true) => eval_expr_with(&args[1], lookup, cx)?,
                    Some(false) => eval_expr_with(&args[2], lookup, cx)?,
                    None => Ev::Err,
                },
            },
            "NOW" => Ev::V(cx.now.clone()),
            _ => match eval_args_with(args, lookup, cx)? {
                Some(a) => call_fn(cx, name, a)?,
                None => Ev::Err,
            },
        },
        Expr::Call(iri, args) => match eval_args_with(args, lookup, cx)? {
            Some(a) => call_fn(cx, &iri.0, a)?,
            None => Ev::Err,
        },
    })
}

fn eval_args_with(
    args: &[Expr],
    lookup: &mut dyn FnMut(&str) -> Result<Option<Term>, ReasonerError>,
    cx: &mut EvalCx,
) -> Result<Option<Vec<Option<Term>>>, ReasonerError> {
    let mut out: Vec<Option<Term>> = Vec::with_capacity(args.len());
    for a in args {
        match eval_expr_with(a, lookup, cx)? {
            Ev::V(t) => out.push(Some(t)),
            Ev::Err => return Ok(None),
        }
    }
    Ok(Some(out))
}

pub(super) fn call_fn(
    cx: &mut EvalCx,
    name: &str,
    args: Vec<Option<Term>>,
) -> Result<Ev, ReasonerError> {
    Ok(match cx.fne.eval_fn(name, args)? {
        Some(t) => Ev::V(t),
        None => Ev::Err,
    })
}

fn binop_with(
    cx: &mut EvalCx,
    lookup: &mut dyn FnMut(&str) -> Result<Option<Term>, ReasonerError>,
    name: &str,
    a: &Expr,
    b: &Expr,
) -> Result<Ev, ReasonerError> {
    match eval_args_with(std::slice::from_ref(a), lookup, cx)? {
        None => Ok(Ev::Err),
        Some(mut av) => match eval_args_with(std::slice::from_ref(b), lookup, cx)? {
            None => Ok(Ev::Err),
            Some(bv) => {
                av.extend(bv);
                call_fn(cx, name, av)
            }
        },
    }
}

fn unop_with(
    cx: &mut EvalCx,
    lookup: &mut dyn FnMut(&str) -> Result<Option<Term>, ReasonerError>,
    name: &str,
    a: &Expr,
) -> Result<Ev, ReasonerError> {
    match eval_args_with(std::slice::from_ref(a), lookup, cx)? {
        Some(av) => call_fn(cx, name, av),
        None => Ok(Ev::Err),
    }
}

fn is_num_lit(l: &Literal) -> bool {
    l.datatype
        .as_ref()
        .is_some_and(|dt| is_numeric_family(&dt.0))
}

/// SPARQL §15.1 ORDER BY 全序比较（供 MIN/MAX 聚合使用）
pub(super) fn sparql_order_cmp(a: &Term, b: &Term) -> Ordering {
    fn rank(t: &Term) -> u8 {
        match t {
            Term::BlankNode(_) => 0,
            Term::NamedNode(_) => 1,
            Term::Literal(_) => 2,
            Term::Triple(_) => 3,
        }
    }
    let ra = rank(a);
    let rb = rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Term::BlankNode(x), Term::BlankNode(y)) => x.cmp(y),
        (Term::NamedNode(x), Term::NamedNode(y)) => x.0.cmp(&y.0),
        (Term::Triple(x), Term::Triple(y)) => sparql_order_cmp(&x.s, &y.s)
            .then_with(|| x.p.0.cmp(&y.p.0))
            .then_with(|| sparql_order_cmp(&x.o, &y.o)),
        (Term::Literal(la), Term::Literal(lb)) => {
            if is_num_lit(la) && is_num_lit(lb) {
                let da = la.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or("");
                let db = lb.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or("");
                if let Some(ord) = compare_numeric_lex(da, &la.lexical, db, &lb.lexical) {
                    return ord;
                }
            }
            let dta = la.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or("");
            let dtb = lb.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or("");
            if dta == XSD_BOOLEAN && dtb == XSD_BOOLEAN {
                let parse_b = |s: &str| match s {
                    "true" | "1" => Some(true),
                    "false" | "0" => Some(false),
                    _ => None,
                };
                if let (Some(ba), Some(bb)) = (parse_b(&la.lexical), parse_b(&lb.lexical)) {
                    return ba.cmp(&bb);
                }
            }
            if dta == XSD_DATETIME && dtb == XSD_DATETIME {
                if let (Some(ta), Some(tb)) =
                    (DateTime::parse(&la.lexical), DateTime::parse(&lb.lexical))
                {
                    return ta.to_epoch_micros().cmp(&tb.to_epoch_micros());
                }
            }
            if la.datatype.is_none()
                && la.lang.is_none()
                && lb.datatype.is_none()
                && lb.lang.is_none()
            {
                return la.lexical.cmp(&lb.lexical);
            }
            (dta, &la.lexical, &la.lang).cmp(&(dtb, &lb.lexical, &lb.lang))
        }
        _ => a.cmp(b),
    }
}

pub(super) struct HeadGen<'a, 'b> {
    pub(super) map: HashMap<String, Term>,
    pub(super) cx: &'b mut EvalCx<'a>,
}

impl HeadGen<'_, '_> {
    fn bnode(&mut self, label: &str) -> Term {
        if let Some(t) = self.map.get(label) {
            return t.clone();
        }
        let t = self.cx.fresh_bnode();
        self.map.insert(label.to_string(), t.clone());
        t
    }
}

fn instantiate_gnode(
    n: &GNode,
    sol: &Solution,
    gen: &mut HeadGen,
    out: &mut Vec<SrlTriple>,
) -> Result<Term, ReasonerError> {
    Ok(match n {
        GNode::Var(v) => match sol.get(v) {
            Some(t) => t.clone(),
            None => {
                return Err(ReasonerError::SrlWellformed(format!(
                    "头模板变量 ?{v} 未在解中绑定（良构性保证被破坏）"
                )))
            }
        },
        GNode::Iri(i) => Term::NamedNode(i.clone()),
        GNode::Literal(l) => Term::Literal(l.clone()),
        GNode::BNode(l) => gen.bnode(l),
        GNode::Nil => Term::NamedNode(NamedNode::new(RDF_NIL)),
        GNode::Collection(ms) => {
            if ms.is_empty() {
                Term::NamedNode(NamedNode::new(RDF_NIL))
            } else {
                let cells: Vec<Term> = (0..ms.len()).map(|_| gen.cx.fresh_bnode()).collect();
                let nil = Term::NamedNode(NamedNode::new(RDF_NIL));
                for (i, m) in ms.iter().enumerate() {
                    let mr = instantiate_gnode(m, sol, gen, out)?;
                    out.push((cells[i].clone(), NamedNode::new(RDF_FIRST), mr));
                    out.push((
                        cells[i].clone(),
                        NamedNode::new(RDF_REST),
                        if i + 1 == ms.len() {
                            nil.clone()
                        } else {
                            cells[i + 1].clone()
                        },
                    ));
                }
                cells[0].clone()
            }
        }
        GNode::BNodePlist(pos) => {
            let root = gen.cx.fresh_bnode();
            instantiate_pred_objects(pos, &root, sol, gen, out)?;
            root
        }
        GNode::TripleTerm(tt) => {
            let s = instantiate_gnode(&tt.s, sol, gen, out)?;
            let o = instantiate_gnode(&tt.o, sol, gen, out)?;
            let p = instantiate_verb(&tt.p, sol)?;
            Term::Triple(Arc::new(TripleTerm::new(s, p, o)))
        }
        GNode::Reified(r) => {
            let s = instantiate_gnode(&r.s, sol, gen, out)?;
            let o = instantiate_gnode(&r.o, sol, gen, out)?;
            let p = instantiate_verb(&r.pred, sol)?;
            let rid = match &r.reifier {
                None => gen.cx.fresh_bnode(),
                Some(ReifierId::Var(v)) => match sol.get(v) {
                    Some(t) => t.clone(),
                    None => {
                        return Err(ReasonerError::SrlWellformed(format!(
                            "reified 模板 reifier 变量 ?{v} 未绑定（良构性保证被破坏）"
                        )))
                    }
                },
                Some(ReifierId::Iri(i)) => Term::NamedNode(i.clone()),
                Some(ReifierId::BNode(l)) => gen.bnode(l),
            };
            out.push((
                rid.clone(),
                NamedNode::new(RDF_REIFIES),
                Term::Triple(Arc::new(TripleTerm::new(s, p, o))),
            ));
            rid
        }
    })
}

fn instantiate_verb(v: &Verb, sol: &Solution) -> Result<NamedNode, ReasonerError> {
    match v {
        Verb::Iri(i) => Ok(i.clone()),
        Verb::A => Ok(NamedNode::new(RDF_TYPE)),
        Verb::Var(x) => match sol.get(x) {
            Some(Term::NamedNode(n)) => Ok(n.clone()),
            Some(_) => Err(ReasonerError::Unsupported(format!(
                "谓语变量 ?{x} 代入非 IRI 项（三元组谓语恒 IRI——fail-closed）"
            ))),
            None => Err(ReasonerError::SrlWellformed(format!(
                "谓语变量 ?{x} 未绑定（良构性保证被破坏）"
            ))),
        },
    }
}

fn instantiate_pred_objects(
    pos: &[PredObjects],
    subj: &Term,
    sol: &Solution,
    gen: &mut HeadGen,
    out: &mut Vec<SrlTriple>,
) -> Result<(), ReasonerError> {
    for po in pos {
        let p = match &po.pred {
            Pred::Iri(i) => i.clone(),
            Pred::A => NamedNode::new(RDF_TYPE),
            Pred::Var(v) => match sol.get(v) {
                Some(Term::NamedNode(n)) => n.clone(),
                Some(_) => {
                    return Err(ReasonerError::Unsupported(format!(
                        "谓语变量 ?{v} 代入非 IRI 项（fail-closed）"
                    )))
                }
                None => {
                    return Err(ReasonerError::SrlWellformed(format!(
                        "谓语变量 ?{v} 未绑定（良构性保证被破坏）"
                    )))
                }
            },
            Pred::Path(_) => {
                return Err(ReasonerError::Unsupported(
                    "模板/DATA 位路径谓语（parser 已拒——防御臂 fail-closed）".into(),
                ))
            }
        };
        for (on, anns) in &po.objects {
            let o = instantiate_gnode(on, sol, gen, out)?;
            out.push((subj.clone(), p.clone(), o.clone()));
            instantiate_anns(anns, subj, &p, &o, sol, gen, out)?;
        }
    }
    Ok(())
}

fn instantiate_anns(
    anns: &[AnnPat],
    s: &Term,
    p: &NamedNode,
    o: &Term,
    sol: &Solution,
    gen: &mut HeadGen,
    out: &mut Vec<SrlTriple>,
) -> Result<(), ReasonerError> {
    let mut reifier: Option<Term> = None;
    for a in anns {
        match a {
            AnnPat::Reifier(id) => {
                let r = match id {
                    None => gen.cx.fresh_bnode(),
                    Some(ReifierId::Var(v)) => match sol.get(v) {
                        Some(t) => t.clone(),
                        None => {
                            return Err(ReasonerError::SrlWellformed(format!(
                                "注解 reifier 变量 ?{v} 未绑定（良构性保证被破坏）"
                            )))
                        }
                    },
                    Some(ReifierId::Iri(i)) => Term::NamedNode(i.clone()),
                    Some(ReifierId::BNode(l)) => gen.bnode(l),
                };
                out.push((
                    r.clone(),
                    NamedNode::new(RDF_REIFIES),
                    Term::Triple(Arc::new(TripleTerm::new(s.clone(), p.clone(), o.clone()))),
                ));
                reifier = Some(r);
            }
            AnnPat::Block(pos) => {
                let r = match &reifier {
                    Some(r) => r.clone(),
                    None => {
                        let r = gen.cx.fresh_bnode();
                        out.push((
                            r.clone(),
                            NamedNode::new(RDF_REIFIES),
                            Term::Triple(Arc::new(TripleTerm::new(
                                s.clone(),
                                p.clone(),
                                o.clone(),
                            ))),
                        ));
                        reifier = Some(r.clone());
                        r
                    }
                };
                instantiate_pred_objects(pos, &r, sol, gen, out)?;
            }
        }
    }
    Ok(())
}

pub(super) fn instantiate_template(
    t: &TmplTriple,
    sol: &Solution,
    gen: &mut HeadGen,
    out: &mut Vec<SrlTriple>,
) -> Result<(), ReasonerError> {
    let s = instantiate_gnode(&t.s, sol, gen, out)?;
    let o = instantiate_gnode(&t.o, sol, gen, out)?;
    let p = match &t.pred {
        Pred::Iri(i) => i.clone(),
        Pred::A => NamedNode::new(RDF_TYPE),
        Pred::Var(v) => match sol.get(v) {
            Some(Term::NamedNode(n)) => n.clone(),
            Some(_) => {
                return Err(ReasonerError::Unsupported(format!(
                    "头谓语变量 ?{v} 代入非 IRI 项（fail-closed）"
                )))
            }
            None => {
                return Err(ReasonerError::SrlWellformed(format!(
                    "头谓语变量 ?{v} 未绑定（良构性保证被破坏）"
                )))
            }
        },
        Pred::Path(_) => {
            return Err(ReasonerError::Unsupported(
                "头模板路径谓语（parser 已拒——防御臂 fail-closed）".into(),
            ))
        }
    };
    out.push((s.clone(), p.clone(), o.clone()));
    instantiate_anns(&t.anns, &s, &p, &o, sol, gen, out)
}

pub(super) fn instantiate_data(
    rs: &SrlRuleSet,
    cx: &mut EvalCx,
) -> Result<SrlGraph, ReasonerError> {
    let mut g = SrlGraph::default();
    let sol = Solution::new();
    let mut gen = HeadGen {
        map: HashMap::new(),
        cx,
    };
    for b in &rs.blocks {
        if let SrlBlock::Data(ts) = b {
            for t in ts {
                let mut out = Vec::new();
                instantiate_data_triple(t, &sol, &mut gen, &mut out)?;
                for tr in out {
                    g.insert(tr);
                }
            }
        }
    }
    Ok(g)
}

fn instantiate_data_triple(
    t: &DataTriple,
    sol: &Solution,
    gen: &mut HeadGen,
    out: &mut Vec<SrlTriple>,
) -> Result<(), ReasonerError> {
    let s = instantiate_gnode(&t.s, sol, gen, out)?;
    let o = instantiate_gnode(&t.o, sol, gen, out)?;
    let p = match &t.pred {
        Pred::Iri(i) => i.clone(),
        Pred::A => NamedNode::new(RDF_TYPE),
        Pred::Var(_) | Pred::Path(_) => {
            return Err(ReasonerError::Unsupported(
                "DATA 位变量/路径谓语（parser 已拒——防御臂 fail-closed）".into(),
            ))
        }
    };
    out.push((s.clone(), p.clone(), o.clone()));
    instantiate_anns(&t.anns, &s, &p, &o, sol, gen, out)
}

/// evalRuleSet 精简出口（直接返回 `GI`）
pub fn eval_ruleset(
    rs: &SrlRuleSet,
    strata: &[Stratum],
    base: &SrlGraph,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
) -> Result<SrlGraph, ReasonerError> {
    Ok(eval_ruleset_full(rs, strata, base, fne, limits)?.0)
}

/// eval_ruleset 全量出口（GI + 运行统计）
pub fn eval_ruleset_full(
    rs: &SrlRuleSet,
    strata: &[Stratum],
    base: &SrlGraph,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
) -> Result<(SrlGraph, SrlRunStats), ReasonerError> {
    let res = super::id_eval::eval_srl_graph_via_id(
        rs,
        strata,
        base,
        fne,
        limits,
        &SrlProofLimits::default(),
        false,
    )?;
    Ok((res.derived, res.stats))
}

/// Issue #95：带首次推导 Provenance 追踪与守卫摘要的 SRL 求值出口。
pub fn eval_ruleset_with_proofs(
    rs: &SrlRuleSet,
    strata: &[Stratum],
    base: &SrlGraph,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
    proof_limits: &SrlProofLimits,
) -> Result<SrlEvalWithProofsResult, ReasonerError> {
    super::id_eval::eval_srl_graph_via_id(rs, strata, base, fne, limits, proof_limits, true)
}
