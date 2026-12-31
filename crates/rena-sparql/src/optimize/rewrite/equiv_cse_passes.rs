//! Issue `#145`: `sameTerm` / 精确安全 `=` 双轨等值闭包与安全作用域 CSE 辅助模块（全迭代，`<= 600` 行）。

use super::analysis::{
    collect_pattern_all_vars, expr_ast_size, expr_free_vars, expr_is_pure_deterministic,
    term_is_exact_same_term_eq_safe, visible_vars,
};
use super::equiv_cse::SegStep;
use crate::algebra::{Expr, GraphPattern, Variable};
use crate::exec::physical::expr_may_raise_static_error;
use rena_rdf::term::{NamedNode, Term};
use std::collections::{BTreeMap, HashMap, HashSet};

type FactSet = HashSet<(String, String)>;

struct UnionFind {
    names: Vec<String>,
    idx: HashMap<String, usize>,
    parent: Vec<usize>,
}

impl UnionFind {
    fn new() -> Self {
        Self {
            names: Vec::new(),
            idx: HashMap::new(),
            parent: Vec::new(),
        }
    }

    fn intern(&mut self, name: &str) -> usize {
        if let Some(&id) = self.idx.get(name) {
            return id;
        }
        let id = self.names.len();
        self.names.push(name.to_string());
        self.idx.insert(name.to_string(), id);
        self.parent.push(id);
        id
    }

    fn find(&mut self, mut x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        while x != root {
            let p = self.parent[x];
            self.parent[x] = root;
            x = p;
        }
        root
    }

    fn union(&mut self, a: &str, b: &str) {
        let ia = self.intern(a);
        let ib = self.intern(b);
        let ra = self.find(ia);
        let rb = self.find(ib);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

#[derive(Clone, Copy)]
enum BinOp {
    And,
    Or,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
}

fn build_bin(op: BinOp, l: Expr, r: Expr) -> Expr {
    let (a, b) = (Box::new(l), Box::new(r));
    match op {
        BinOp::And => Expr::And(a, b),
        BinOp::Or => Expr::Or(a, b),
        BinOp::Eq => Expr::Eq(a, b),
        BinOp::Ne => Expr::Ne(a, b),
        BinOp::Lt => Expr::Lt(a, b),
        BinOp::Le => Expr::Le(a, b),
        BinOp::Gt => Expr::Gt(a, b),
        BinOp::Ge => Expr::Ge(a, b),
        BinOp::Add => Expr::Add(a, b),
        BinOp::Sub => Expr::Sub(a, b),
        BinOp::Mul => Expr::Mul(a, b),
        BinOp::Div => Expr::Div(a, b),
    }
}

#[inline]
fn push_expr_children_ref<'a>(e: &'a Expr, stack: &mut Vec<&'a Expr>) {
    match e {
        Expr::Not(a) => stack.push(a),
        Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Eq(a, b)
        | Expr::Ne(a, b)
        | Expr::Lt(a, b)
        | Expr::Le(a, b)
        | Expr::Gt(a, b)
        | Expr::Ge(a, b)
        | Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::Div(a, b) => {
            stack.push(a);
            stack.push(b);
        }
        Expr::FunctionCall { args, .. } => stack.extend(args),
        Expr::Variable(_) | Expr::Term(_) | Expr::Exists(_) | Expr::NotExists(_) => {}
    }
}

fn decompose_bin(e: Expr) -> Result<(BinOp, Box<Expr>, Box<Expr>), Expr> {
    Ok(match e {
        Expr::And(a, b) => (BinOp::And, a, b),
        Expr::Or(a, b) => (BinOp::Or, a, b),
        Expr::Eq(a, b) => (BinOp::Eq, a, b),
        Expr::Ne(a, b) => (BinOp::Ne, a, b),
        Expr::Lt(a, b) => (BinOp::Lt, a, b),
        Expr::Le(a, b) => (BinOp::Le, a, b),
        Expr::Gt(a, b) => (BinOp::Gt, a, b),
        Expr::Ge(a, b) => (BinOp::Ge, a, b),
        Expr::Add(a, b) => (BinOp::Add, a, b),
        Expr::Sub(a, b) => (BinOp::Sub, a, b),
        Expr::Mul(a, b) => (BinOp::Mul, a, b),
        Expr::Div(a, b) => (BinOp::Div, a, b),
        other => return Err(other),
    })
}

fn replace_subexpr_iter(root: Expr, target: &Expr, rep: &Variable) -> (Expr, bool) {
    enum Work {
        Visit(Expr),
        Not,
        Bin(BinOp),
        Fn(NamedNode, usize),
    }
    let (mut work, mut out, mut hit) = (vec![Work::Visit(root)], Vec::new(), false);
    while let Some(w) = work.pop() {
        match w {
            Work::Visit(e) => {
                if &e == target {
                    out.push(Expr::Variable(rep.clone()));
                    hit = true;
                    continue;
                }
                match decompose_bin(e) {
                    Ok((op, a, b)) => {
                        work.push(Work::Bin(op));
                        work.push(Work::Visit(*b));
                        work.push(Work::Visit(*a));
                    }
                    Err(Expr::Not(a)) => {
                        work.push(Work::Not);
                        work.push(Work::Visit(*a));
                    }
                    Err(Expr::FunctionCall { iri, args }) => {
                        let n = args.len();
                        work.push(Work::Fn(iri, n));
                        for a in args.into_iter().rev() {
                            work.push(Work::Visit(a));
                        }
                    }
                    Err(leaf) => out.push(leaf),
                }
            }
            Work::Not => {
                let a = out.pop().expect("not arg");
                out.push(Expr::Not(Box::new(a)));
            }
            Work::Bin(op) => {
                let (r, l) = (out.pop().expect("bin r"), out.pop().expect("bin l"));
                out.push(build_bin(op, l, r));
            }
            Work::Fn(iri, n) => {
                let start = out.len() - n;
                let args = out.split_off(start);
                out.push(Expr::FunctionCall { iri, args });
            }
        }
    }
    (out.pop().expect("replace root"), hit)
}

#[inline]
fn term_key(t: &Term) -> String {
    format!("{t:?}")
}

fn push_var_const(map: &mut HashMap<String, Vec<(String, Term)>>, var: &str, tk: String, t: Term) {
    let list = map.entry(var.to_string()).or_default();
    if !list.iter().any(|(k, _)| k == &tk) {
        list.push((tk, t));
    }
}

#[allow(clippy::too_many_arguments)]
fn record_filter_conjuncts(
    expr: &Expr,
    same_facts: &mut FactSet,
    eq_facts: &mut FactSet,
    mut same_uf: Option<&mut UnionFind>,
    mut exact_uf: Option<&mut UnionFind>,
    mut same_consts: Option<&mut HashMap<String, Vec<(String, Term)>>>,
    mut exact_consts: Option<&mut HashMap<String, Vec<(String, Term)>>>,
    rebound: &HashSet<String>,
) {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::And(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            Expr::FunctionCall { iri, args }
                if iri.0.eq_ignore_ascii_case("SAMETERM") && args.len() == 2 =>
            {
                match (&args[0], &args[1]) {
                    (Expr::Variable(a), Expr::Variable(b)) => {
                        if !rebound.contains(&a.0) && !rebound.contains(&b.0) {
                            if let Some(uf) = same_uf.as_deref_mut() {
                                uf.union(&a.0, &b.0);
                            }
                            if let Some(uf) = exact_uf.as_deref_mut() {
                                uf.union(&a.0, &b.0);
                            }
                        }
                    }
                    (Expr::Variable(v), Expr::Term(t)) | (Expr::Term(t), Expr::Variable(v)) => {
                        let tk = term_key(t);
                        same_facts.insert((v.0.clone(), tk.clone()));
                        if !rebound.contains(&v.0) {
                            if let Some(uf) = same_uf.as_deref_mut() {
                                uf.intern(&v.0);
                            }
                            if let Some(map) = same_consts.as_deref_mut() {
                                push_var_const(map, &v.0, tk.clone(), t.clone());
                            }
                            if term_is_exact_same_term_eq_safe(t) {
                                if let Some(uf) = exact_uf.as_deref_mut() {
                                    uf.intern(&v.0);
                                }
                                if let Some(map) = exact_consts.as_deref_mut() {
                                    push_var_const(map, &v.0, tk, t.clone());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Expr::Eq(a, b) => match (&**a, &**b) {
                (Expr::Variable(va), Expr::Variable(vb)) => {
                    if !rebound.contains(&va.0) && !rebound.contains(&vb.0) {
                        if let Some(uf) = exact_uf.as_deref_mut() {
                            uf.union(&va.0, &vb.0);
                        }
                    }
                }
                (Expr::Variable(v), Expr::Term(t)) | (Expr::Term(t), Expr::Variable(v))
                    if term_is_exact_same_term_eq_safe(t) =>
                {
                    let tk = term_key(t);
                    eq_facts.insert((v.0.clone(), tk.clone()));
                    if !rebound.contains(&v.0) {
                        if let Some(uf) = exact_uf.as_deref_mut() {
                            uf.intern(&v.0);
                        }
                        if let Some(map) = exact_consts.as_deref_mut() {
                            push_var_const(map, &v.0, tk, t.clone());
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn collect_base_facts(base: &GraphPattern) -> (FactSet, FactSet) {
    enum Work<'a> {
        Down(&'a GraphPattern),
        Join2,
        Union2,
        AddFilter(&'a Expr),
    }
    let empty = HashSet::new();
    let (mut stack, mut res) = (vec![Work::Down(base)], Vec::<(FactSet, FactSet)>::new());
    while let Some(w) = stack.pop() {
        match w {
            Work::Down(p) => match p {
                GraphPattern::Filter { expr, inner } => {
                    stack.push(Work::AddFilter(expr));
                    stack.push(Work::Down(inner));
                }
                GraphPattern::Join(l, r) => {
                    stack.push(Work::Join2);
                    stack.push(Work::Down(r));
                    stack.push(Work::Down(l));
                }
                GraphPattern::Union(l, r) => {
                    stack.push(Work::Union2);
                    stack.push(Work::Down(r));
                    stack.push(Work::Down(l));
                }
                GraphPattern::LeftJoin { left, .. }
                | GraphPattern::SemiJoin { left, .. }
                | GraphPattern::AntiJoin { left, .. }
                | GraphPattern::Graph { inner: left, .. }
                | GraphPattern::Project { inner: left, .. }
                | GraphPattern::Distinct(left)
                | GraphPattern::Reduced(left)
                | GraphPattern::OrderBy { inner: left, .. }
                | GraphPattern::Slice { inner: left, .. } => stack.push(Work::Down(left)),
                _ => res.push((HashSet::new(), HashSet::new())),
            },
            Work::AddFilter(e) => {
                if let Some((sf, ef)) = res.last_mut() {
                    record_filter_conjuncts(e, sf, ef, None, None, None, None, &empty);
                }
            }
            Work::Join2 => {
                let (rs, re) = res.pop().expect("jr");
                let (ls, le) = res.last_mut().expect("jl");
                ls.extend(rs);
                le.extend(re);
            }
            Work::Union2 => {
                let (rs, re) = res.pop().expect("ur");
                let (ls, le) = res.last_mut().expect("ul");
                ls.retain(|x| rs.contains(x));
                le.retain(|x| re.contains(x));
            }
        }
    }
    res.pop().unwrap_or_default()
}

pub(super) fn derive_equivalence_filters(
    base: &GraphPattern,
    steps: &[SegStep],
    derived: &mut Vec<Expr>,
    budget: &mut usize,
    changed: &mut bool,
) {
    let base_vis = visible_vars(base);
    let (mut same_facts, mut eq_facts) = collect_base_facts(base);
    let (mut same_uf, mut exact_uf) = (UnionFind::new(), UnionFind::new());
    let (mut same_consts, mut exact_consts) = (HashMap::new(), HashMap::new());
    let mut rebound = HashSet::new();

    for st in steps {
        match st {
            SegStep::Extend(v, _) => {
                rebound.insert(v.0.clone());
            }
            SegStep::Filter(expr) => {
                record_filter_conjuncts(
                    expr,
                    &mut same_facts,
                    &mut eq_facts,
                    Some(&mut same_uf),
                    Some(&mut exact_uf),
                    Some(&mut same_consts),
                    Some(&mut exact_consts),
                    &rebound,
                );
            }
        }
    }

    type EqClassBucket = (Vec<String>, Vec<(String, Term)>);
    let collect_classes = |uf: &mut UnionFind, consts: &HashMap<String, Vec<(String, Term)>>| {
        let mut by_root: HashMap<usize, EqClassBucket> = HashMap::new();
        for id in 0..uf.names.len() {
            let root = uf.find(id);
            let name = uf.names[id].clone();
            let entry = by_root.entry(root).or_default();
            entry.0.push(name.clone());
            if let Some(cs) = consts.get(&name) {
                for (tk, t) in cs {
                    if !entry.1.iter().any(|(k, _)| k == tk) {
                        entry.1.push((tk.clone(), t.clone()));
                    }
                }
            }
        }
        by_root
    };

    let mut pending: BTreeMap<(bool, String, String), Term> = BTreeMap::new();
    for (_root, (vars, cs)) in collect_classes(&mut same_uf, &same_consts) {
        if cs.is_empty() || vars.len() < 2 {
            continue;
        }
        for v in vars {
            if !base_vis.contains(&v) {
                continue;
            }
            for (tk, t) in &cs {
                if !same_facts.contains(&(v.clone(), tk.clone())) {
                    pending.insert((true, v.clone(), tk.clone()), t.clone());
                }
            }
        }
    }
    for (_root, (vars, cs)) in collect_classes(&mut exact_uf, &exact_consts) {
        if cs.is_empty() || vars.len() < 2 {
            continue;
        }
        for v in vars {
            if !base_vis.contains(&v) {
                continue;
            }
            for (tk, t) in &cs {
                let k = (v.clone(), tk.clone());
                if !same_facts.contains(&k)
                    && !eq_facts.contains(&k)
                    && !pending.contains_key(&(true, v.clone(), tk.clone()))
                {
                    pending.insert((false, v.clone(), tk.clone()), t.clone());
                }
            }
        }
    }

    let cap = (*budget).min(32);
    for ((is_same, var, _tk), term) in pending {
        if derived.len() >= cap || *budget == 0 {
            break;
        }
        *budget -= 1;
        *changed = true;
        derived.push(if is_same {
            Expr::FunctionCall {
                iri: NamedNode::new("SAMETERM"),
                args: vec![Expr::Variable(Variable(var)), Expr::Term(term)],
            }
        } else {
            Expr::Eq(
                Box::new(Expr::Variable(Variable(var))),
                Box::new(Expr::Term(term)),
            )
        });
    }
}

pub(super) fn try_apply_cse(
    base: &GraphPattern,
    steps: &mut Vec<SegStep>,
    cse_counter: &mut usize,
    budget: &mut usize,
    changed: &mut bool,
) {
    struct CseCand {
        expr: Expr,
        size: usize,
        count: usize,
        first_idx: usize,
        last_idx: usize,
    }
    for _pass in 0..8 {
        if *budget < 2 {
            break;
        }
        let mut cands: HashMap<String, CseCand> = HashMap::new();
        for (idx, st) in steps.iter().enumerate() {
            let root = match st {
                SegStep::Filter(e) | SegStep::Extend(_, e) => e,
            };
            let mut stack = vec![root];
            while let Some(sub) = stack.pop() {
                push_expr_children_ref(sub, &mut stack);
                if matches!(sub, Expr::FunctionCall { iri, .. } if iri.0.eq_ignore_ascii_case("BOUND"))
                {
                    continue;
                }
                let size = expr_ast_size(sub);
                if size < 4 || !expr_is_pure_deterministic(sub) || expr_may_raise_static_error(sub)
                {
                    continue;
                }
                let key = format!("{sub:?}");
                cands
                    .entry(key)
                    .and_modify(|c| {
                        c.count += 1;
                        c.first_idx = c.first_idx.min(idx);
                        c.last_idx = c.last_idx.max(idx);
                    })
                    .or_insert_with(|| CseCand {
                        expr: sub.clone(),
                        size,
                        count: 1,
                        first_idx: idx,
                        last_idx: idx,
                    });
            }
        }

        let mut best: Option<(String, CseCand)> = None;
        for (key, cand) in cands {
            if cand.count < 2 {
                continue;
            }
            let fv = expr_free_vars(&cand.expr);
            if steps[cand.first_idx..cand.last_idx]
                .iter()
                .any(|s| matches!(s, SegStep::Extend(v, _) if fv.contains(&v.0)))
            {
                continue;
            }
            let take = match &best {
                None => true,
                Some((bk, bc)) => {
                    (cand.size, usize::MAX - cand.first_idx) > (bc.size, usize::MAX - bc.first_idx)
                        || (cand.size == bc.size && cand.first_idx == bc.first_idx && key < *bk)
                }
            };
            if take {
                best = Some((key, cand));
            }
        }
        let Some((_, chosen)) = best else { break };

        let mut used = collect_pattern_all_vars(base);
        for st in steps.iter() {
            match st {
                SegStep::Filter(e) => used.extend(expr_free_vars(e)),
                SegStep::Extend(v, e) => {
                    used.insert(v.0.clone());
                    used.extend(expr_free_vars(e));
                }
            }
        }
        let cse_var = loop {
            let name = format!("__rena_cse_{}", *cse_counter);
            *cse_counter += 1;
            if !used.contains(&name) {
                break Variable(name);
            }
        };

        let mut any_hit = false;
        for st in &mut steps[chosen.first_idx..=chosen.last_idx] {
            match st {
                SegStep::Filter(e) | SegStep::Extend(_, e) => {
                    let old = std::mem::replace(e, Expr::Variable(cse_var.clone()));
                    let (new_e, hit) = replace_subexpr_iter(old, &chosen.expr, &cse_var);
                    *e = new_e;
                    any_hit |= hit;
                }
            }
        }
        if !any_hit {
            break;
        }
        steps.insert(chosen.first_idx, SegStep::Extend(cse_var, chosen.expr));
        *budget -= 2;
        *changed = true;
    }
}
