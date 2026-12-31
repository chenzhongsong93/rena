//! OWL RL/RDFS/EL 整数 `IdFactStore` 求值与增量/DRed 内核（Issue #152 `T-08`, `T-09`）

use crate::engine::{
    quad_cmp, ClosureResult, DeletionOutcome, IncrementalOutcome, MaterializeLimits,
    MaterializeStats,
};
use crate::error::ReasonerError;
use crate::id_fact_store::{
    IdDerivationLog, IdFactStore, IdQuad, LayeredIdFactStore, OwlTermInterner, NONE_ID,
};
use crate::rule::{
    vocab, BodyAtom, BuiltinAtom, LiteralCheck, Rule, RuleHead, RuleTerm, TripleAtom,
};
use crate::stratify::CompiledRules;
use rena_rdf::term::{Quad, Term};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy)]
enum IdTerm {
    Var(u16),
    Const(u32),
    Never,
}

#[derive(Clone, Copy)]
struct IdTripleAtom {
    s: IdTerm,
    p: IdTerm,
    o: IdTerm,
}

enum IdBodyAtom {
    Pos(IdTripleAtom),
    Neg(IdTripleAtom),
    Builtin(IdBuiltin),
}

enum IdBuiltin {
    LiteralType {
        lit: u16,
        dt: u16,
        check: LiteralCheck,
    },
    SameValue {
        a: u16,
        b: u16,
    },
    DifferentValue {
        a: u16,
        b: u16,
    },
    ListMembers {
        list: u16,
        out: u16,
    },
    Distinct {
        a: u16,
        b: u16,
    },
    ChainReach {
        list: u16,
        start: u16,
        end: u16,
    },
    AllMembersOk {
        list: u16,
        y: u16,
    },
    KeyMatch {
        list: u16,
        x: u16,
        y: u16,
    },
    Skolem {
        seed: &'static str,
        inputs: Vec<u16>,
        out: u16,
    },
}

enum IdHead {
    Triples(Vec<IdTripleAtom>),
    Conflict { focus: u16 },
}

struct CompiledIdRule {
    rule_id: &'static str,
    stratum: u32,
    num_vars: usize,
    body: Vec<IdBodyAtom>,
    head: IdHead,
    pos_index: Vec<usize>,
    first_non_pos_idx: usize,
    lit_obj: Vec<bool>,
    dedup_mask: Vec<Option<[bool; 3]>>,
    seed_dedup_mask: Vec<Option<[bool; 3]>>,
}

struct IdSlots {
    inline: [u32; 16],
    spill: Vec<u32>,
}

impl IdSlots {
    fn new(num_vars: usize) -> Self {
        Self {
            inline: [NONE_ID; 16],
            spill: if num_vars > 16 {
                vec![NONE_ID; num_vars - 16]
            } else {
                Vec::new()
            },
        }
    }

    #[inline]
    fn get(&self, slot: u16) -> u32 {
        let idx = slot as usize;
        if idx < 16 {
            self.inline[idx]
        } else {
            self.spill[idx - 16]
        }
    }

    #[inline]
    fn set(&mut self, slot: u16, val: u32) {
        let idx = slot as usize;
        if idx < 16 {
            self.inline[idx] = val;
        } else {
            self.spill[idx - 16] = val;
        }
    }
}

struct OutSinkId<'a> {
    total: &'a LayeredIdFactStore,
    new_facts: &'a mut IdFactStore,
    base_count: usize,
    max_derived: u64,
    prov: Option<(&'a mut IdDerivationLog, u64)>,
}

impl OutSinkId<'_> {
    fn push(
        &mut self,
        iq: IdQuad,
        rule: &CompiledIdRule,
        slots: &IdSlots,
        interner: &OwlTermInterner,
    ) -> Result<(), ReasonerError> {
        if self.total.contains(&iq)
            || !self
                .new_facts
                .insert_with_lit(iq, interner.is_literal(iq.o))
        {
            return Ok(());
        }
        if let Some((log, max_records)) = self.prov.as_mut() {
            let premises = premises_of_id(rule, slots, iq.g);
            log.record(iq, rule.rule_id, premises, *max_records);
        }
        let derived = (self.total.len() - self.base_count + self.new_facts.len()) as u64;
        if derived > self.max_derived {
            return Err(ReasonerError::QuotaExceeded {
                what: "派生三元组",
                actual: derived,
                max: self.max_derived,
            });
        }
        Ok(())
    }
}

fn compile_rules_id(rs: &CompiledRules, interner: &mut OwlTermInterner) -> Vec<CompiledIdRule> {
    rs.rules
        .iter()
        .enumerate()
        .map(|(ri, rule)| compile_one_rule(rule, rs.strata[ri], interner))
        .collect()
}

fn intern_rule_var(vars: &mut HashMap<&'static str, u16>, name: &'static str) -> u16 {
    if let Some(&s) = vars.get(name) {
        return s;
    }
    let s = vars.len() as u16;
    vars.insert(name, s);
    s
}

fn intern_rule_term(
    vars: &mut HashMap<&'static str, u16>,
    interner: &mut OwlTermInterner,
    rt: &RuleTerm,
    is_pred: bool,
) -> IdTerm {
    match rt {
        RuleTerm::Var(n) => IdTerm::Var(intern_rule_var(vars, n)),
        RuleTerm::Const(t) => {
            if is_pred && !matches!(t, Term::NamedNode(_)) {
                IdTerm::Never
            } else {
                IdTerm::Const(interner.intern_term(t))
            }
        }
    }
}

fn compile_one_rule(rule: &Rule, stratum: u32, interner: &mut OwlTermInterner) -> CompiledIdRule {
    let mut vars: HashMap<&'static str, u16> = HashMap::new();
    let mut body = Vec::with_capacity(rule.body.len());
    let mut pos_index = Vec::new();
    for (i, ba) in rule.body.iter().enumerate() {
        match ba {
            BodyAtom::Pos(a) => {
                pos_index.push(i);
                body.push(IdBodyAtom::Pos(IdTripleAtom {
                    s: intern_rule_term(&mut vars, interner, &a.s, false),
                    p: intern_rule_term(&mut vars, interner, &a.p, true),
                    o: intern_rule_term(&mut vars, interner, &a.o, false),
                }));
            }
            BodyAtom::Neg(a) => {
                body.push(IdBodyAtom::Neg(IdTripleAtom {
                    s: intern_rule_term(&mut vars, interner, &a.s, false),
                    p: intern_rule_term(&mut vars, interner, &a.p, true),
                    o: intern_rule_term(&mut vars, interner, &a.o, false),
                }));
            }
            BodyAtom::Builtin(b) => {
                let compiled_b = match b {
                    BuiltinAtom::LiteralType { lit, dt, check } => IdBuiltin::LiteralType {
                        lit: intern_rule_var(&mut vars, lit),
                        dt: intern_rule_var(&mut vars, dt),
                        check: *check,
                    },
                    BuiltinAtom::SameValue { a, b } => IdBuiltin::SameValue {
                        a: intern_rule_var(&mut vars, a),
                        b: intern_rule_var(&mut vars, b),
                    },
                    BuiltinAtom::DifferentValue { a, b } => IdBuiltin::DifferentValue {
                        a: intern_rule_var(&mut vars, a),
                        b: intern_rule_var(&mut vars, b),
                    },
                    BuiltinAtom::ListMembers { list, out } => IdBuiltin::ListMembers {
                        list: intern_rule_var(&mut vars, list),
                        out: intern_rule_var(&mut vars, out),
                    },
                    BuiltinAtom::Distinct { a, b } => IdBuiltin::Distinct {
                        a: intern_rule_var(&mut vars, a),
                        b: intern_rule_var(&mut vars, b),
                    },
                    BuiltinAtom::ChainReach { list, start, end } => IdBuiltin::ChainReach {
                        list: intern_rule_var(&mut vars, list),
                        start: intern_rule_var(&mut vars, start),
                        end: intern_rule_var(&mut vars, end),
                    },
                    BuiltinAtom::AllMembersOk { list, y } => IdBuiltin::AllMembersOk {
                        list: intern_rule_var(&mut vars, list),
                        y: intern_rule_var(&mut vars, y),
                    },
                    BuiltinAtom::KeyMatch { list, x, y } => IdBuiltin::KeyMatch {
                        list: intern_rule_var(&mut vars, list),
                        x: intern_rule_var(&mut vars, x),
                        y: intern_rule_var(&mut vars, y),
                    },
                    BuiltinAtom::Skolem { seed, inputs, out } => IdBuiltin::Skolem {
                        seed,
                        inputs: inputs
                            .iter()
                            .map(|v| intern_rule_var(&mut vars, v))
                            .collect(),
                        out: intern_rule_var(&mut vars, out),
                    },
                };
                body.push(IdBodyAtom::Builtin(compiled_b));
            }
        }
    }

    let head = match &rule.head {
        RuleHead::Triples(atoms) => IdHead::Triples(
            atoms
                .iter()
                .map(|a| IdTripleAtom {
                    s: intern_rule_term(&mut vars, interner, &a.s, false),
                    p: intern_rule_term(&mut vars, interner, &a.p, true),
                    o: intern_rule_term(&mut vars, interner, &a.o, false),
                })
                .collect(),
        ),
        RuleHead::Conflict { focus } => IdHead::Conflict {
            focus: intern_rule_var(&mut vars, focus),
        },
    };

    // ADR-V4 literal object pushdown & ADR-V5 projection dedup mask (1:1 同 engine.rs)
    let mut lit_vars: HashSet<&'static str> = HashSet::new();
    for a in &rule.body {
        if let BodyAtom::Builtin(b) = a {
            match b {
                BuiltinAtom::SameValue { a, b } | BuiltinAtom::DifferentValue { a, b } => {
                    lit_vars.insert(*a);
                    lit_vars.insert(*b);
                }
                BuiltinAtom::LiteralType { lit, .. } => {
                    lit_vars.insert(*lit);
                }
                _ => {}
            }
        }
    }
    let lit_obj: Vec<bool> = rule
        .body
        .iter()
        .map(|a| match a {
            BodyAtom::Pos(TripleAtom {
                o: RuleTerm::Var(name),
                ..
            }) => lit_vars.contains(name),
            _ => false,
        })
        .collect();

    let head_vars: HashSet<&'static str> = match &rule.head {
        RuleHead::Triples(atoms) => atoms.iter().flat_map(atom_vars_iter).collect(),
        RuleHead::Conflict { focus } => HashSet::from([*focus]),
    };
    let body_vars: Vec<Vec<&'static str>> = rule.body.iter().map(body_atom_vars_vec).collect();
    let mut seed_dedup_mask: Vec<Option<[bool; 3]>> = vec![None; rule.body.len()];
    for (i, a) in rule.body.iter().enumerate() {
        if let BodyAtom::Pos(atom) = a {
            let mut other_vars: HashSet<&'static str> = head_vars.clone();
            for (j, bv) in body_vars.iter().enumerate() {
                if j != i {
                    other_vars.extend(bv.iter().copied());
                }
            }
            let counts: HashMap<&'static str, usize> =
                atom_vars_iter(atom).fold(HashMap::new(), |mut m, v| {
                    *m.entry(v).or_insert(0) += 1;
                    m
                });
            let mask = [&atom.s, &atom.p, &atom.o].map(|t| match t {
                RuleTerm::Var(name) => {
                    other_vars.contains(name) || counts.get(name).copied().unwrap_or(0) > 1
                }
                RuleTerm::Const(_) => false,
            });
            let has_dead = [&atom.s, &atom.p, &atom.o]
                .iter()
                .zip(mask)
                .any(|(t, live)| matches!(t, RuleTerm::Var(_)) && !live);
            if has_dead {
                seed_dedup_mask[i] = Some(mask);
            }
        }
    }
    let mut needed: Vec<HashSet<&'static str>> = vec![HashSet::new(); rule.body.len()];
    let mut acc = head_vars;
    for (i, bv) in body_vars.iter().enumerate().rev() {
        needed[i] = acc.clone();
        acc.extend(bv.iter().copied());
    }
    let mut bound_before: HashSet<&'static str> = HashSet::new();
    let mut dedup_mask: Vec<Option<[bool; 3]>> = vec![None; rule.body.len()];
    for (i, a) in rule.body.iter().enumerate() {
        if let BodyAtom::Pos(atom) = a {
            let counts: HashMap<&'static str, usize> =
                atom_vars_iter(atom).fold(HashMap::new(), |mut m, v| {
                    *m.entry(v).or_insert(0) += 1;
                    m
                });
            let mask = [&atom.s, &atom.p, &atom.o].map(|t| match t {
                RuleTerm::Var(name) => {
                    needed[i].contains(name)
                        || counts.get(name).copied().unwrap_or(0) > 1
                        || bound_before.contains(name)
                }
                RuleTerm::Const(_) => false,
            });
            let has_dead = [&atom.s, &atom.p, &atom.o]
                .iter()
                .zip(mask)
                .any(|(t, live)| matches!(t, RuleTerm::Var(_)) && !live);
            if has_dead {
                dedup_mask[i] = Some(mask);
            }
        }
        match a {
            BodyAtom::Pos(atom) | BodyAtom::Neg(atom) => bound_before.extend(atom_vars_iter(atom)),
            BodyAtom::Builtin(b) => bound_before.extend(builtin_out_vars_vec(b)),
        }
    }

    let first_non_pos_idx = body
        .iter()
        .position(|a| !matches!(a, IdBodyAtom::Pos(_)))
        .unwrap_or(body.len());

    CompiledIdRule {
        rule_id: rule.id,
        stratum,
        num_vars: vars.len(),
        body,
        head,
        pos_index,
        first_non_pos_idx,
        lit_obj,
        dedup_mask,
        seed_dedup_mask,
    }
}

fn atom_vars_iter(a: &TripleAtom) -> impl Iterator<Item = &'static str> + '_ {
    [&a.s, &a.p, &a.o].into_iter().filter_map(|t| match t {
        RuleTerm::Var(n) => Some(*n),
        RuleTerm::Const(_) => None,
    })
}

fn body_atom_vars_vec(a: &BodyAtom) -> Vec<&'static str> {
    match a {
        BodyAtom::Pos(t) | BodyAtom::Neg(t) => atom_vars_iter(t).collect(),
        BodyAtom::Builtin(b) => match b {
            BuiltinAtom::LiteralType { lit, dt, .. } => vec![*lit, *dt],
            BuiltinAtom::SameValue { a, b }
            | BuiltinAtom::DifferentValue { a, b }
            | BuiltinAtom::Distinct { a, b } => vec![*a, *b],
            BuiltinAtom::ListMembers { list, out } => vec![*list, *out],
            BuiltinAtom::ChainReach { list, start, end } => vec![*list, *start, *end],
            BuiltinAtom::AllMembersOk { list, y } => vec![*list, *y],
            BuiltinAtom::KeyMatch { list, x, y } => vec![*list, *x, *y],
            BuiltinAtom::Skolem { inputs, out, .. } => {
                let mut v = inputs.to_vec();
                v.push(*out);
                v
            }
        },
    }
}

fn builtin_out_vars_vec(b: &BuiltinAtom) -> Vec<&'static str> {
    match b {
        BuiltinAtom::LiteralType { dt, .. } => vec![*dt],
        BuiltinAtom::SameValue { .. }
        | BuiltinAtom::DifferentValue { .. }
        | BuiltinAtom::Distinct { .. }
        | BuiltinAtom::KeyMatch { .. } => Vec::new(),
        BuiltinAtom::ListMembers { out, .. } => vec![*out],
        BuiltinAtom::ChainReach { start, end, .. } => vec![*start, *end],
        BuiltinAtom::AllMembersOk { y, .. } => vec![*y],
        BuiltinAtom::Skolem { out, .. } => vec![*out],
    }
}

#[inline]
fn resolve_id(it: IdTerm, slots: &IdSlots) -> Option<u32> {
    match it {
        IdTerm::Const(c) => Some(c),
        IdTerm::Var(v) => {
            let val = slots.get(v);
            (val != NONE_ID).then_some(val)
        }
        IdTerm::Never => None,
    }
}

fn premises_of_id(rule: &CompiledIdRule, slots: &IdSlots, g: u32) -> Vec<IdQuad> {
    rule.body
        .iter()
        .filter_map(|a| match a {
            IdBodyAtom::Pos(atom) => {
                let s = resolve_id(atom.s, slots)?;
                let p = resolve_id(atom.p, slots)?;
                let o = resolve_id(atom.o, slots)?;
                Some(IdQuad { g, s, p, o })
            }
            _ => None,
        })
        .collect()
}

fn instantiate_head_id(
    rule: &CompiledIdRule,
    slots: &IdSlots,
    first_g: u32,
    interner: &OwlTermInterner,
    sink: &mut OutSinkId<'_>,
) -> Result<(), ReasonerError> {
    match &rule.head {
        IdHead::Triples(atoms) => {
            for a in atoms {
                let Some(s) = resolve_id(a.s, slots) else {
                    continue;
                };
                let Some(p) = resolve_id(a.p, slots) else {
                    continue;
                };
                if !interner.is_named_node(p) {
                    continue;
                }
                let Some(o) = resolve_id(a.o, slots) else {
                    continue;
                };
                sink.push(
                    IdQuad {
                        g: first_g,
                        s,
                        p,
                        o,
                    },
                    rule,
                    slots,
                    interner,
                )?;
            }
        }
        IdHead::Conflict { focus } => {
            let s = slots.get(*focus);
            if s != NONE_ID {
                sink.push(
                    IdQuad {
                        g: first_g,
                        s,
                        p: interner.rdf_type_id,
                        o: interner.owl_nothing_id,
                    },
                    rule,
                    slots,
                    interner,
                )?;
            }
        }
    }
    Ok(())
}

#[inline]
fn term_matches_id(it: IdTerm, val: u32, slots: &IdSlots) -> bool {
    match it {
        IdTerm::Const(c) => c == val,
        IdTerm::Var(v) => {
            let b = slots.get(v);
            b == NONE_ID || b == val
        }
        IdTerm::Never => false,
    }
}

fn candidates_id<'a>(
    store: &'a IdFactStore,
    atom: IdTripleAtom,
    slots: &IdSlots,
    interner: &OwlTermInterner,
    require_lit_obj: bool,
) -> &'a [IdQuad] {
    let pred_id: Option<u32> = match atom.p {
        IdTerm::Const(c) => {
            if !interner.is_named_node(c) {
                return &[];
            }
            Some(c)
        }
        IdTerm::Var(v) => {
            let b = slots.get(v);
            if b != NONE_ID {
                if !interner.is_named_node(b) {
                    return &[];
                }
                Some(b)
            } else {
                None
            }
        }
        IdTerm::Never => return &[],
    };
    let s_bound = resolve_id(atom.s, slots);
    let o_bound = resolve_id(atom.o, slots);
    if require_lit_obj {
        if let Some(o) = o_bound {
            if !interner.is_literal(o) {
                return &[];
            }
        }
    }
    match (pred_id, s_bound, o_bound) {
        (Some(p), Some(s), _) => store.by_pred_s.get(&(p, s)).map_or(&[], Vec::as_slice),
        (Some(p), None, Some(o)) => store.by_pred_o.get(&(p, o)).map_or(&[], Vec::as_slice),
        (Some(p), None, None) => store.by_pred.get(&p).map_or(&[], Vec::as_slice),
        (None, Some(s), _) => store.by_s.get(&s).map_or(&[], Vec::as_slice),
        (None, None, Some(o)) => store.by_o.get(&o).map_or(&[], Vec::as_slice),
        (None, None, None) if require_lit_obj && store.lit_complete => store.lit_objs.as_slice(),
        (None, None, None) => store.as_slice(),
    }
}

fn candidates_layered<'a>(
    store: &'a LayeredIdFactStore,
    atom: IdTripleAtom,
    slots: &IdSlots,
    interner: &OwlTermInterner,
    require_lit_obj: bool,
) -> (&'a [IdQuad], &'a [IdQuad]) {
    let a = candidates_id(&store.base, atom, slots, interner, require_lit_obj);
    if store.overlay.is_empty() {
        (a, &[])
    } else {
        let b = candidates_id(&store.overlay, atom, slots, interner, require_lit_obj);
        (a, b)
    }
}

#[inline]
fn unify_triple_id(
    atom: IdTripleAtom,
    iq: IdQuad,
    slots: &mut IdSlots,
    interner: &OwlTermInterner,
) -> Option<[(u16, u32); 3]> {
    let mut bound = [(u16::MAX, NONE_ID); 3];
    let mut n = 0usize;

    match atom.s {
        IdTerm::Const(c) => {
            if c != iq.s {
                return None;
            }
        }
        IdTerm::Var(v) => {
            let cur = slots.get(v);
            if cur != NONE_ID {
                if cur != iq.s {
                    return None;
                }
            } else {
                slots.set(v, iq.s);
                bound[n] = (v, NONE_ID);
                n += 1;
            }
        }
        IdTerm::Never => return None,
    }

    match atom.p {
        IdTerm::Const(c) => {
            if c != iq.p {
                undo_slots(slots, &bound[..n]);
                return None;
            }
        }
        IdTerm::Var(v) => {
            let cur = slots.get(v);
            if cur != NONE_ID {
                if !interner.is_named_node(cur) || cur != iq.p {
                    undo_slots(slots, &bound[..n]);
                    return None;
                }
            } else {
                slots.set(v, iq.p);
                bound[n] = (v, NONE_ID);
                n += 1;
            }
        }
        IdTerm::Never => {
            undo_slots(slots, &bound[..n]);
            return None;
        }
    }

    match atom.o {
        IdTerm::Const(c) => {
            if c != iq.o {
                undo_slots(slots, &bound[..n]);
                return None;
            }
        }
        IdTerm::Var(v) => {
            let cur = slots.get(v);
            if cur != NONE_ID {
                if cur != iq.o {
                    undo_slots(slots, &bound[..n]);
                    return None;
                }
            } else {
                slots.set(v, iq.o);
                bound[n] = (v, NONE_ID);
            }
        }
        IdTerm::Never => {
            undo_slots(slots, &bound[..n]);
            return None;
        }
    }
    Some(bound)
}

#[inline]
fn undo_slots(slots: &mut IdSlots, bound: &[(u16, u32)]) {
    for &(slot, prev) in bound {
        if slot != u16::MAX {
            slots.set(slot, prev);
        }
    }
}

fn parse_id_list_members(
    total: &LayeredIdFactStore,
    head: u32,
    interner: &OwlTermInterner,
) -> Option<Vec<u32>> {
    let mut members = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = head;
    loop {
        if cur == interner.rdf_nil_id {
            return Some(members);
        }
        if !visited.insert(cur) {
            return None;
        }
        let mut first_it = total.iter_by_pred_s(interner.rdf_first_id, cur);
        let first = first_it.next()?;
        if first_it.next().is_some() {
            return None;
        }
        members.push(first.o);
        let mut rest_it = total.iter_by_pred_s(interner.rdf_rest_id, cur);
        let rest = rest_it.next()?;
        if rest_it.next().is_some() {
            return None;
        }
        cur = rest.o;
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_at_id(
    rule: &CompiledIdRule,
    body_idx: usize,
    skip_idx: usize,
    slots: &mut IdSlots,
    first_g: Option<u32>,
    total: &LayeredIdFactStore,
    delta: Option<(&IdFactStore, usize)>,
    interner: &mut OwlTermInterner,
    sink: &mut OutSinkId<'_>,
) -> Result<(), ReasonerError> {
    if body_idx == skip_idx {
        return eval_at_id(
            rule,
            body_idx + 1,
            skip_idx,
            slots,
            first_g,
            total,
            delta,
            interner,
            sink,
        );
    }
    if body_idx == rule.body.len() {
        return instantiate_head_id(rule, slots, first_g.unwrap_or(NONE_ID), interner, sink);
    }
    match &rule.body[body_idx] {
        IdBodyAtom::Pos(atom) => {
            let is_first_pos = first_g.is_none();
            let require_lit = rule.lit_obj[body_idx];
            let (cands_a, cands_b): (&[IdQuad], &[IdQuad]) = match delta {
                Some((ds, k)) if rule.pos_index.get(k) == Some(&body_idx) => {
                    (candidates_id(ds, *atom, slots, interner, require_lit), &[])
                }
                _ => candidates_layered(total, *atom, slots, interner, require_lit),
            };
            let mut seen: Option<HashSet<[u32; 4]>> =
                rule.dedup_mask[body_idx].map(|_| HashSet::new());
            for &iq in cands_a.iter().chain(cands_b.iter()) {
                if require_lit && !interner.is_literal(iq.o) {
                    continue;
                }
                if !term_matches_id(atom.s, iq.s, slots)
                    || !term_matches_id(atom.p, iq.p, slots)
                    || !term_matches_id(atom.o, iq.o, slots)
                {
                    continue;
                }
                if let (Some(seen_set), Some(mask)) = (seen.as_mut(), rule.dedup_mask[body_idx]) {
                    let key = [
                        if mask[0] { iq.s } else { 0 },
                        if mask[1] { iq.p } else { 0 },
                        if mask[2] { iq.o } else { 0 },
                        if is_first_pos {
                            iq.g.saturating_add(1)
                        } else {
                            0
                        },
                    ];
                    if !seen_set.insert(key) {
                        continue;
                    }
                }
                if let Some(bound) = unify_triple_id(*atom, iq, slots, interner) {
                    let next_fg = if is_first_pos { Some(iq.g) } else { first_g };
                    let res = eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        next_fg,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                    undo_slots(slots, &bound);
                    res?;
                }
            }
            Ok(())
        }
        IdBodyAtom::Neg(atom) => {
            let fg = first_g.unwrap_or(NONE_ID);
            if let (Some(s), Some(p), Some(o)) = (
                resolve_id(atom.s, slots),
                resolve_id(atom.p, slots),
                resolve_id(atom.o, slots),
            ) {
                if interner.is_named_node(p) && !total.contains(&IdQuad { g: fg, s, p, o }) {
                    return eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                }
            }
            Ok(())
        }
        IdBodyAtom::Builtin(b) => match b {
            IdBuiltin::LiteralType { lit, dt, check } => {
                let lid = slots.get(*lit);
                if let Some(dt_id) = interner.eval_literal_type(lid, *check) {
                    let prev = slots.get(*dt);
                    slots.set(*dt, dt_id);
                    let res = eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                    slots.set(*dt, prev);
                    return res;
                }
                Ok(())
            }
            IdBuiltin::SameValue { a, b } => {
                if interner.eval_same_diff(slots.get(*a), slots.get(*b), true) {
                    return eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                }
                Ok(())
            }
            IdBuiltin::DifferentValue { a, b } => {
                if interner.eval_same_diff(slots.get(*a), slots.get(*b), false) {
                    return eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                }
                Ok(())
            }
            IdBuiltin::Distinct { a, b } => {
                let va = slots.get(*a);
                let vb = slots.get(*b);
                if va != NONE_ID && vb != NONE_ID && va != vb {
                    return eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                }
                Ok(())
            }
            IdBuiltin::ListMembers { list, out } => {
                let head = slots.get(*list);
                if head == NONE_ID {
                    return Ok(());
                }
                let Some(members) = parse_id_list_members(total, head, interner) else {
                    return Ok(());
                };
                let prev = slots.get(*out);
                for m in members {
                    slots.set(*out, m);
                    let res = eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                    if res.is_err() {
                        slots.set(*out, prev);
                        return res;
                    }
                }
                slots.set(*out, prev);
                Ok(())
            }
            IdBuiltin::ChainReach { list, start, end } => {
                let head = slots.get(*list);
                if head == NONE_ID {
                    return Ok(());
                }
                let Some(preds) = parse_id_list_members(total, head, interner) else {
                    return Ok(());
                };
                if preds.is_empty() || !preds.iter().all(|&p| interner.is_named_node(p)) {
                    return Ok(());
                }
                let mut frontier: Vec<(u32, u32)> = total
                    .iter_by_pred(preds[0])
                    .map(|iq| (iq.s, iq.o))
                    .collect();
                for &p in &preds[1..] {
                    let mut next = Vec::new();
                    for (x, mid) in frontier {
                        for iq in total.iter_by_pred_s(p, mid) {
                            next.push((x, iq.o));
                        }
                    }
                    frontier = next;
                }
                let mut seen: HashSet<(u32, u32)> = HashSet::new();
                let prev_s = slots.get(*start);
                let prev_e = slots.get(*end);
                for pair in frontier {
                    if seen.insert(pair) {
                        slots.set(*start, pair.0);
                        slots.set(*end, pair.1);
                        let res = eval_at_id(
                            rule,
                            body_idx + 1,
                            skip_idx,
                            slots,
                            first_g,
                            total,
                            delta,
                            interner,
                            sink,
                        );
                        if res.is_err() {
                            slots.set(*start, prev_s);
                            slots.set(*end, prev_e);
                            return res;
                        }
                    }
                }
                slots.set(*start, prev_s);
                slots.set(*end, prev_e);
                Ok(())
            }
            IdBuiltin::AllMembersOk { list, y } => {
                let head = slots.get(*list);
                if head == NONE_ID {
                    return Ok(());
                }
                let Some(classes) = parse_id_list_members(total, head, interner) else {
                    return Ok(());
                };
                if classes.is_empty() {
                    return Ok(());
                }
                let mut acc: Option<HashSet<u32>> = None;
                for &c in &classes {
                    let set: HashSet<u32> = total
                        .iter_by_pred_o(interner.rdf_type_id, c)
                        .map(|iq| iq.s)
                        .collect();
                    acc = Some(match acc {
                        None => set,
                        Some(a) => a.intersection(&set).copied().collect(),
                    });
                }
                let mut insts: Vec<u32> = acc.unwrap_or_default().into_iter().collect();
                insts.sort_unstable();
                let prev = slots.get(*y);
                for inst in insts {
                    slots.set(*y, inst);
                    let res = eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                    if res.is_err() {
                        slots.set(*y, prev);
                        return res;
                    }
                }
                slots.set(*y, prev);
                Ok(())
            }
            IdBuiltin::KeyMatch { list, x, y } => {
                let head = slots.get(*list);
                let vx = slots.get(*x);
                let vy = slots.get(*y);
                if head == NONE_ID || vx == NONE_ID || vy == NONE_ID {
                    return Ok(());
                }
                let Some(keys) = parse_id_list_members(total, head, interner) else {
                    return Ok(());
                };
                let all_match = keys.iter().all(|&kp| {
                    if !interner.is_named_node(kp) {
                        return false;
                    }
                    let xs: Vec<u32> = total.iter_by_pred_s(kp, vx).map(|iq| iq.o).collect();
                    !xs.is_empty() && total.iter_by_pred_s(kp, vy).any(|qy| xs.contains(&qy.o))
                });
                if all_match {
                    return eval_at_id(
                        rule,
                        body_idx + 1,
                        skip_idx,
                        slots,
                        first_g,
                        total,
                        delta,
                        interner,
                        sink,
                    );
                }
                Ok(())
            }
            IdBuiltin::Skolem { seed, inputs, out } => {
                let mut terms: Vec<&Term> = Vec::with_capacity(inputs.len());
                for &v in inputs {
                    let id = slots.get(v);
                    if id == NONE_ID {
                        return Ok(());
                    }
                    terms.push(interner.term(id));
                }
                let nn = crate::profiles::el_skolem_iri(seed, &terms);
                let skolem_id = interner.intern_named(&nn);
                let prev = slots.get(*out);
                slots.set(*out, skolem_id);
                let res = eval_at_id(
                    rule,
                    body_idx + 1,
                    skip_idx,
                    slots,
                    first_g,
                    total,
                    delta,
                    interner,
                    sink,
                );
                slots.set(*out, prev);
                res
            }
        },
    }
}

fn rule_const_preds_present(
    rule: &CompiledIdRule,
    total: &LayeredIdFactStore,
    interner: &OwlTermInterner,
    skip_idx: usize,
) -> bool {
    for (idx, ba) in rule.body.iter().enumerate() {
        if idx == skip_idx {
            continue;
        }
        if let IdBodyAtom::Pos(atom) = ba {
            match atom.p {
                IdTerm::Const(p) => {
                    if !interner.is_named_node(p) || !total.has_pred(p) {
                        return false;
                    }
                }
                IdTerm::Never => return false,
                IdTerm::Var(_) => {}
            }
        }
    }
    true
}

fn eval_rule_id(
    rule: &CompiledIdRule,
    total: &LayeredIdFactStore,
    interner: &mut OwlTermInterner,
    sink: &mut OutSinkId<'_>,
) -> Result<(), ReasonerError> {
    if !rule_const_preds_present(rule, total, interner, usize::MAX) {
        return Ok(());
    }
    let mut slots = IdSlots::new(rule.num_vars);
    eval_at_id(
        rule,
        0,
        usize::MAX,
        &mut slots,
        None,
        total,
        None,
        interner,
        sink,
    )
}

fn eval_rule_id_delta(
    rule: &CompiledIdRule,
    total: &LayeredIdFactStore,
    delta: &IdFactStore,
    k: usize,
    interner: &mut OwlTermInterner,
    sink: &mut OutSinkId<'_>,
) -> Result<(), ReasonerError> {
    let delta_body_idx = rule.pos_index[k];
    let IdBodyAtom::Pos(atom) = &rule.body[delta_body_idx] else {
        return Ok(());
    };
    match atom.p {
        IdTerm::Const(p) => {
            if !interner.is_named_node(p) || !delta.by_pred.contains_key(&p) {
                return Ok(());
            }
        }
        IdTerm::Never => return Ok(()),
        IdTerm::Var(_) => {}
    }
    let require_lit = rule.lit_obj[delta_body_idx];
    if require_lit && delta.lit_complete && delta.lit_objs.is_empty() {
        return Ok(());
    }
    if !rule_const_preds_present(rule, total, interner, delta_body_idx) {
        return Ok(());
    }
    let mut slots = IdSlots::new(rule.num_vars);
    let delta_cands = candidates_id(delta, *atom, &slots, interner, require_lit);
    if delta_cands.is_empty() {
        return Ok(());
    }
    if delta_body_idx == 0 {
        return eval_at_id(
            rule,
            0,
            usize::MAX,
            &mut slots,
            None,
            total,
            Some((delta, k)),
            interner,
            sink,
        );
    }
    if delta_body_idx < rule.first_non_pos_idx {
        if let IdBodyAtom::Pos(body0_atom) = &rule.body[0] {
            let (b0_a, b0_b) =
                candidates_layered(total, *body0_atom, &slots, interner, rule.lit_obj[0]);
            let body0_len = b0_a.len() + b0_b.len();
            if body0_len == 0 {
                return Ok(());
            }
            if delta_cands.len() <= body0_len {
                // Delta-First：先由增量侧绑定变量再回跳 body[0..]，对非头/连接自由槽按 seed_dedup_mask 折叠，保留 body[0] 对 first_g 与命名图的语义
                let mut seen_seed: Option<HashSet<[u32; 3]>> = (delta_cands.len() > 1)
                    .then_some(())
                    .and(rule.seed_dedup_mask[delta_body_idx])
                    .map(|_| HashSet::new());
                for &iq in delta_cands {
                    if require_lit && !interner.is_literal(iq.o) {
                        continue;
                    }
                    if !term_matches_id(atom.s, iq.s, &slots)
                        || !term_matches_id(atom.p, iq.p, &slots)
                        || !term_matches_id(atom.o, iq.o, &slots)
                    {
                        continue;
                    }
                    if let (Some(seen), Some(mask)) =
                        (seen_seed.as_mut(), rule.seed_dedup_mask[delta_body_idx])
                    {
                        let key = [
                            if mask[0] { iq.s } else { 0 },
                            if mask[1] { iq.p } else { 0 },
                            if mask[2] { iq.o } else { 0 },
                        ];
                        if !seen.insert(key) {
                            continue;
                        }
                    }
                    if let Some(bound) = unify_triple_id(*atom, iq, &mut slots, interner) {
                        let res = eval_at_id(
                            rule,
                            0,
                            delta_body_idx,
                            &mut slots,
                            None,
                            total,
                            None,
                            interner,
                            sink,
                        );
                        undo_slots(&mut slots, &bound);
                        res?;
                    }
                }
                return Ok(());
            }
        }
    }
    eval_at_id(
        rule,
        0,
        usize::MAX,
        &mut slots,
        None,
        total,
        Some((delta, k)),
        interner,
        sink,
    )
}

pub(crate) fn run_ids(
    base: &[Quad],
    rs: &CompiledRules,
    fail_on_conflict: bool,
    limits: &MaterializeLimits,
    semi_naive: bool,
) -> Result<(ClosureResult, LayeredIdFactStore, OwlTermInterner), ReasonerError> {
    let mut interner = OwlTermInterner::new();
    let mut base_store = IdFactStore::default();
    let mut base_ids: HashSet<IdQuad> = HashSet::with_capacity(base.len());
    for q in base {
        let iq = interner.intern_quad(q);
        base_ids.insert(iq);
        base_store.insert_with_lit(iq, interner.is_literal(iq.o));
    }
    let mut total = LayeredIdFactStore::from_base(base_store);
    let id_rules = compile_rules_id(rs, &mut interner);
    let base_count = total.len();
    let mut stats = MaterializeStats::default();
    let mut prov_log = IdDerivationLog::new();

    // ① run-once 空体公理规则
    let mut run_once_new = IdFactStore::default();
    for rule in &id_rules {
        if rule.body.is_empty() {
            let mut sink = OutSinkId {
                total: &total,
                new_facts: &mut run_once_new,
                base_count,
                max_derived: limits.max_derived_triples,
                prov: (limits.max_derivation_records > 0)
                    .then_some((&mut prov_log, limits.max_derivation_records)),
            };
            eval_rule_id(rule, &total, &mut interner, &mut sink)?;
        }
    }
    for &iq in run_once_new.as_slice() {
        total.insert_with_lit(iq, interner.is_literal(iq.o));
    }
    total.maybe_compact();

    // ② 逐 stratum 半朴素定点迭代
    for stratum in 0..=rs.max_stratum {
        let mut delta: Option<IdFactStore> = None;
        loop {
            stats.rounds += 1;
            if stats.rounds > limits.max_rounds {
                return Err(ReasonerError::QuotaExceeded {
                    what: "物化轮数",
                    actual: u64::from(stats.rounds),
                    max: u64::from(limits.max_rounds),
                });
            }
            let mut new_facts = IdFactStore::default();
            for rule in &id_rules {
                if rule.stratum != stratum || rule.body.is_empty() {
                    continue;
                }
                let mut sink = OutSinkId {
                    total: &total,
                    new_facts: &mut new_facts,
                    base_count,
                    max_derived: limits.max_derived_triples,
                    prov: (limits.max_derivation_records > 0)
                        .then_some((&mut prov_log, limits.max_derivation_records)),
                };
                match (semi_naive, delta.as_ref()) {
                    (true, Some(d)) => {
                        for k in 0..rule.pos_index.len() {
                            eval_rule_id_delta(rule, &total, d, k, &mut interner, &mut sink)?;
                        }
                    }
                    _ => eval_rule_id(rule, &total, &mut interner, &mut sink)?,
                }
            }
            if new_facts.is_empty() {
                break;
            }
            for &iq in new_facts.as_slice() {
                total.insert_with_lit(iq, interner.is_literal(iq.o));
            }
            total.maybe_compact();
            let derived_so_far = (total.len() - base_count) as u64;
            if derived_so_far > limits.max_derived_triples {
                return Err(ReasonerError::QuotaExceeded {
                    what: "派生三元组",
                    actual: derived_so_far,
                    max: limits.max_derived_triples,
                });
            }
            delta = Some(new_facts);
        }
    }

    let mut derived: Vec<Quad> = total
        .iter_all()
        .filter(|iq| !base_ids.contains(iq))
        .map(|iq| interner.quad(iq))
        .collect();
    derived.sort_by(quad_cmp);
    stats.derived_new = derived.len() as u64;
    stats.conflicts = count_conflicts_in_quads(&derived);
    if fail_on_conflict && stats.conflicts > 0 {
        return Err(ReasonerError::MaterializeConflict(format!(
            "{} 条 T(·, rdf:type, owl:Nothing) 冲突派生",
            stats.conflicts
        )));
    }
    stats.derivation_records_truncated = prov_log.truncated;
    let derivations = if limits.max_derivation_records > 0 {
        prov_log.into_map(&interner)
    } else {
        HashMap::new()
    };
    Ok((
        ClosureResult {
            derived,
            stats,
            derivations,
        },
        total,
        interner,
    ))
}

pub(crate) fn run_incremental_ids(
    total: &mut LayeredIdFactStore,
    interner: &mut OwlTermInterner,
    seed_quads: &[Quad],
    derived_existing: usize,
    rs: &CompiledRules,
    fail_on_conflict: bool,
    limits: &MaterializeLimits,
) -> Result<IncrementalOutcome, ReasonerError> {
    let mut seed_ids: Vec<IdQuad> = Vec::with_capacity(seed_quads.len());
    for q in seed_quads {
        let iq = interner.intern_quad(q);
        if total.insert_with_lit(iq, interner.is_literal(iq.o)) {
            seed_ids.push(iq);
        }
    }
    if seed_ids.is_empty() {
        return Ok((Vec::new(), 0, MaterializeStats::default(), HashMap::new()));
    }
    let id_rules = compile_rules_id(rs, interner);
    let mut accum = IdFactStore::default();
    for &iq in &seed_ids {
        accum.insert_with_lit(iq, interner.is_literal(iq.o));
    }
    let base_count = total.len().saturating_sub(derived_existing);
    let mut stats = MaterializeStats::default();
    let mut prov_log = IdDerivationLog::new();
    let mut new_derived_ids: Vec<IdQuad> = Vec::new();

    for stratum in 0..=rs.max_stratum {
        let mut delta = accum.clone();
        loop {
            stats.rounds += 1;
            if stats.rounds > limits.max_rounds {
                return Err(ReasonerError::QuotaExceeded {
                    what: "物化轮数",
                    actual: u64::from(stats.rounds),
                    max: u64::from(limits.max_rounds),
                });
            }
            let mut new_facts = IdFactStore::default();
            for rule in &id_rules {
                if rule.stratum != stratum || rule.body.is_empty() {
                    continue;
                }
                let mut sink = OutSinkId {
                    total,
                    new_facts: &mut new_facts,
                    base_count,
                    max_derived: limits.max_derived_triples,
                    prov: (limits.max_derivation_records > 0)
                        .then_some((&mut prov_log, limits.max_derivation_records)),
                };
                for k in 0..rule.pos_index.len() {
                    eval_rule_id_delta(rule, total, &delta, k, interner, &mut sink)?;
                }
            }
            if new_facts.is_empty() {
                break;
            }
            new_derived_ids.extend_from_slice(new_facts.as_slice());
            for &iq in new_facts.as_slice() {
                let is_lit = interner.is_literal(iq.o);
                total.insert_with_lit(iq, is_lit);
                accum.insert_with_lit(iq, is_lit);
            }
            let derived_so_far = (total.len() - base_count) as u64;
            if derived_so_far > limits.max_derived_triples {
                return Err(ReasonerError::QuotaExceeded {
                    what: "派生三元组",
                    actual: derived_so_far,
                    max: limits.max_derived_triples,
                });
            }
            delta = new_facts;
        }
    }
    total.maybe_compact();

    let new_derived: Vec<Quad> = new_derived_ids
        .iter()
        .map(|&iq| interner.quad(iq))
        .collect();
    stats.derived_new = new_derived.len() as u64;
    stats.conflicts = count_conflicts_in_quads(&new_derived);
    if fail_on_conflict && stats.conflicts > 0 {
        return Err(ReasonerError::MaterializeConflict(format!(
            "{} 条 T(·, rdf:type, owl:Nothing) 冲突派生",
            stats.conflicts
        )));
    }
    stats.derivation_records_truncated = prov_log.truncated;
    let derivations = if limits.max_derivation_records > 0 {
        prov_log.into_map(interner)
    } else {
        HashMap::new()
    };
    Ok((new_derived, seed_ids.len(), stats, derivations))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_deletion_incremental_from_ids(
    total: &LayeredIdFactStore,
    interner: &mut OwlTermInterner,
    asserted_prime: &[Quad],
    del: &[Quad],
    rs: &CompiledRules,
    fail_on_conflict: bool,
    limits: &MaterializeLimits,
    materialize_total_prime: bool,
) -> Result<(DeletionOutcome, LayeredIdFactStore, HashSet<IdQuad>), ReasonerError> {
    let id_rules = compile_rules_id(rs, interner);
    let del_ids: Vec<IdQuad> = del
        .iter()
        .filter_map(|q| interner.try_lookup_quad(q))
        .collect();
    let del_set: HashSet<IdQuad> = del_ids.iter().copied().collect();
    let asserted_set: HashSet<IdQuad> = asserted_prime
        .iter()
        .filter_map(|q| interner.try_lookup_quad(q))
        .collect();

    // ① OD 标记传播
    let (marked, mark_rounds) =
        compute_deletion_marks_ids(total, &del_ids, &id_rules, interner, limits)?;
    // ② OD_rem = marked \ asserted'
    let od_remove: HashSet<IdQuad> = marked
        .iter()
        .copied()
        .filter(|iq| !asserted_set.contains(iq))
        .collect();
    // ③ D'' = total \ del \ OD_rem
    let mut dpp_base = IdFactStore::default();
    for iq in total.iter_all() {
        if !del_set.contains(&iq) && !od_remove.contains(&iq) {
            dpp_base.insert_with_lit(iq, interner.is_literal(iq.o));
        }
    }
    let mut dpp = LayeredIdFactStore::from_base(dpp_base);

    // ④ 受影响规则 = 头谓语 ∈ OD 谓语集
    let affected_pred: HashSet<u32> = marked.iter().map(|iq| iq.p).collect();
    let affected: Vec<usize> = id_rules
        .iter()
        .enumerate()
        .filter_map(|(ri, rule)| {
            let hit = match &rule.head {
                IdHead::Triples(atoms) => atoms.iter().any(|a| match a.p {
                    IdTerm::Const(c) => affected_pred.contains(&c),
                    IdTerm::Var(_) => true,
                    IdTerm::Never => false,
                }),
                IdHead::Conflict { .. } => affected_pred.contains(&interner.rdf_type_id),
            };
            hit.then_some(ri)
        })
        .collect();

    let mut stats = MaterializeStats {
        rounds: mark_rounds,
        ..Default::default()
    };
    let mut prov_log = IdDerivationLog::new();
    let rederived_ids = run_deletion_rederive_ids(
        &mut dpp,
        &affected,
        &id_rules,
        interner,
        limits,
        asserted_prime.len(),
        &mut stats,
        &mut prov_log,
    )?;

    let rederived: Vec<Quad> = rederived_ids.iter().map(|&iq| interner.quad(iq)).collect();
    stats.derived_new = rederived.len() as u64;
    stats.conflicts = count_conflicts_in_quads(&rederived);
    if fail_on_conflict && stats.conflicts > 0 {
        return Err(ReasonerError::MaterializeConflict(format!(
            "{} 条 T(·, rdf:type, owl:Nothing) 冲突派生",
            stats.conflicts
        )));
    }

    let total_prime = if materialize_total_prime {
        let mut out: Vec<Quad> = dpp.iter_all().map(|iq| interner.quad(iq)).collect();
        out.sort_by(quad_cmp);
        out
    } else {
        Vec::new()
    };
    stats.derivation_records_truncated = prov_log.truncated;
    let derivations = if limits.max_derivation_records > 0 {
        prov_log.into_map(interner)
    } else {
        HashMap::new()
    };
    Ok((
        DeletionOutcome {
            total_prime,
            rederived,
            stats,
            derivations,
        },
        dpp,
        asserted_set,
    ))
}

fn compute_deletion_marks_ids(
    total: &LayeredIdFactStore,
    del: &[IdQuad],
    id_rules: &[CompiledIdRule],
    interner: &mut OwlTermInterner,
    limits: &MaterializeLimits,
) -> Result<(HashSet<IdQuad>, u32), ReasonerError> {
    let mut marked: HashSet<IdQuad> = del.iter().copied().collect();
    let mut delta = IdFactStore::default();
    for &iq in del {
        delta.insert_with_lit(iq, interner.is_literal(iq.o));
    }
    let mut accum = LayeredIdFactStore::from_base(delta.clone());
    let mut rounds = 0u32;
    loop {
        rounds += 1;
        if rounds > limits.max_rounds {
            return Err(ReasonerError::QuotaExceeded {
                what: "物化轮数",
                actual: u64::from(rounds),
                max: u64::from(limits.max_rounds),
            });
        }
        let mut new_marks = IdFactStore::default();
        for rule in id_rules {
            if rule.body.is_empty() {
                continue;
            }
            for k in 0..rule.pos_index.len() {
                let mut sink = OutSinkId {
                    total: &accum,
                    new_facts: &mut new_marks,
                    base_count: 0,
                    max_derived: u64::MAX,
                    prov: None,
                };
                eval_rule_id_delta(rule, total, &delta, k, interner, &mut sink)?;
            }
        }
        if new_marks.is_empty() {
            break;
        }
        for &iq in new_marks.as_slice() {
            marked.insert(iq);
            accum.insert_with_lit(iq, interner.is_literal(iq.o));
        }
        accum.maybe_compact();
        delta = new_marks;
    }
    Ok((marked, rounds))
}

#[allow(clippy::too_many_arguments)]
fn run_deletion_rederive_ids(
    dpp: &mut LayeredIdFactStore,
    affected: &[usize],
    id_rules: &[CompiledIdRule],
    interner: &mut OwlTermInterner,
    limits: &MaterializeLimits,
    base_count: usize,
    stats: &mut MaterializeStats,
    prov_log: &mut IdDerivationLog,
) -> Result<Vec<IdQuad>, ReasonerError> {
    let mut rederived = Vec::new();
    let mut delta: Option<IdFactStore> = None;
    loop {
        stats.rounds += 1;
        if stats.rounds > limits.max_rounds {
            return Err(ReasonerError::QuotaExceeded {
                what: "物化轮数",
                actual: u64::from(stats.rounds),
                max: u64::from(limits.max_rounds),
            });
        }
        let mut new_facts = IdFactStore::default();
        for &ri in affected {
            let rule = &id_rules[ri];
            let mut sink = OutSinkId {
                total: dpp,
                new_facts: &mut new_facts,
                base_count,
                max_derived: limits.max_derived_triples,
                prov: (limits.max_derivation_records > 0)
                    .then_some((prov_log, limits.max_derivation_records)),
            };
            match delta.as_ref() {
                Some(d) => {
                    if rule.body.is_empty() {
                        continue;
                    }
                    for k in 0..rule.pos_index.len() {
                        eval_rule_id_delta(rule, dpp, d, k, interner, &mut sink)?;
                    }
                }
                None => eval_rule_id(rule, dpp, interner, &mut sink)?,
            }
        }
        if new_facts.is_empty() {
            break;
        }
        rederived.extend_from_slice(new_facts.as_slice());
        for &iq in new_facts.as_slice() {
            dpp.insert_with_lit(iq, interner.is_literal(iq.o));
        }
        dpp.maybe_compact();
        let derived_so_far = (dpp.len() - base_count) as u64;
        if derived_so_far > limits.max_derived_triples {
            return Err(ReasonerError::QuotaExceeded {
                what: "派生三元组",
                actual: derived_so_far,
                max: limits.max_derived_triples,
            });
        }
        delta = Some(new_facts);
    }
    Ok(rederived)
}

fn count_conflicts_in_quads(quads: &[Quad]) -> u64 {
    let ty = vocab::nn(vocab::RDF_TYPE);
    let nothing = Term::NamedNode(vocab::nn(vocab::OWL_NOTHING));
    quads.iter().filter(|q| q.p == ty && q.o == nothing).count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owl_rl::owl_rl_rules;
    use crate::rule::{atom, clit, cnn, pos, v, LiteralCheck, RlConfig, Rule, RuleHead};
    use crate::stratify::compile;
    use rena_rdf::term::{Literal, NamedNode};

    fn nn(s: &str) -> NamedNode {
        NamedNode::new(format!("http://example/{s}"))
    }

    fn typed_lit(lex: &str, dt: &str) -> Term {
        Term::Literal(Literal {
            lexical: lex.to_string(),
            datatype: Some(vocab::nn(dt)),
            lang: None,
            dir: None,
        })
    }

    fn simple_lit(lex: String) -> Term {
        Term::Literal(Literal {
            lexical: lex,
            datatype: None,
            lang: None,
            dir: None,
        })
    }

    #[test]
    fn delta_first_matches_naive_on_named_graphs_multi_join_and_literals() {
        let rules = owl_rl_rules(&RlConfig::default());
        let compiled = compile(rules).expect("compile owl rl");
        let g1 = nn("g1");
        let g2 = nn("g2");
        let seed = vec![
            Quad::triple(
                Term::NamedNode(nn("Grad")),
                vocab::nn(vocab::RDFS_SUBCLASSOF),
                Term::NamedNode(nn("Person")),
            ),
            Quad::triple(
                Term::NamedNode(nn("Person")),
                vocab::nn(vocab::RDFS_SUBCLASSOF),
                Term::NamedNode(nn("Agent")),
            ),
            Quad {
                g: Some(g1.clone()),
                s: Term::NamedNode(nn("C1")),
                p: vocab::nn(vocab::RDFS_SUBCLASSOF),
                o: Term::NamedNode(nn("C2")),
            },
            Quad {
                g: Some(g2.clone()),
                s: Term::NamedNode(nn("C2")),
                p: vocab::nn(vocab::RDFS_SUBCLASSOF),
                o: Term::NamedNode(nn("C3")),
            },
            Quad::triple(
                Term::NamedNode(nn("l0")),
                nn("tag"),
                typed_lit("01", vocab::XSD_INTEGER),
            ),
        ];
        // 先跑全量闭包基准
        let mut all_base = seed.clone();
        let extra_ins: Vec<Vec<Quad>> = (0..25)
            .map(|i| {
                vec![
                    Quad::triple(
                        Term::NamedNode(nn(&format!("u{i}"))),
                        vocab::nn(vocab::RDF_TYPE),
                        Term::NamedNode(nn("Grad")),
                    ),
                    Quad::triple(
                        Term::NamedNode(nn(&format!("l{i}"))),
                        nn("tag"),
                        simple_lit(format!("t{i}")),
                    ),
                ]
            })
            .collect();
        for batch in &extra_ins {
            all_base.extend(batch.iter().cloned());
        }
        let limits = MaterializeLimits::default();
        let (full_res, _, _) =
            run_ids(&all_base, &compiled, false, &limits, false).expect("full naive");
        let full_set: HashSet<Quad> = full_res.derived.into_iter().collect();

        // 增量起点 + 25 批增量更新
        let (init_res, mut hot_store, mut interner) =
            run_ids(&seed, &compiled, false, &limits, true).expect("init semi-naive");
        let mut inc_set: HashSet<Quad> = init_res.derived.into_iter().collect();
        for batch in &extra_ins {
            let (new_derived, _, _, _) = run_incremental_ids(
                &mut hot_store,
                &mut interner,
                batch,
                inc_set.len(),
                &compiled,
                false,
                &limits,
            )
            .expect("inc batch");
            inc_set.extend(new_derived);
        }
        assert_eq!(
            inc_set, full_set,
            "增量 Delta-First 与全量朴素闭包必须逐字一致"
        );

        // 多连接变量 + dedup_mask 场景验证：c1(?a ?b) 已存在，增量插入 ?x -> ?b -> ?z 不得被静态 dedup_mask 误裁剪
        let custom = compile(vec![Rule {
            id: "multi-join",
            spec_id: "multi-join",
            body: vec![
                pos(v("a"), cnn("http://example/p1"), v("b")),
                pos(v("b"), cnn("http://example/p2"), v("c")),
                pos(v("x"), cnn("http://example/p3"), v("a")),
            ],
            head: RuleHead::Triples(vec![atom(v("x"), cnn("http://example/out"), v("c"))]),
        }])
        .unwrap();
        let init_mj = vec![
            Quad::triple(
                Term::NamedNode(nn("a1")),
                nn("p1"),
                Term::NamedNode(nn("b1")),
            ),
            Quad::triple(
                Term::NamedNode(nn("a1")),
                nn("p1"),
                Term::NamedNode(nn("b2")),
            ),
            Quad::triple(
                Term::NamedNode(nn("b1")),
                nn("p2"),
                Term::NamedNode(nn("c1")),
            ),
            Quad::triple(
                Term::NamedNode(nn("b2")),
                nn("p2"),
                Term::NamedNode(nn("c2")),
            ),
        ];
        let (_, mut mj_store, mut mj_int) =
            run_ids(&init_mj, &custom, false, &limits, true).unwrap();
        let (mj_der, _, _, _) = run_incremental_ids(
            &mut mj_store,
            &mut mj_int,
            &[Quad::triple(
                Term::NamedNode(nn("x1")),
                nn("p3"),
                Term::NamedNode(nn("a1")),
            )],
            0,
            &custom,
            false,
            &limits,
        )
        .unwrap();
        let mj_set: HashSet<Quad> = mj_der.into_iter().collect();
        assert!(mj_set.contains(&Quad::triple(
            Term::NamedNode(nn("x1")),
            nn("out"),
            Term::NamedNode(nn("c1"))
        )));
        assert!(mj_set.contains(&Quad::triple(
            Term::NamedNode(nn("x1")),
            nn("out"),
            Term::NamedNode(nn("c2"))
        )));
        assert_eq!(mj_set.len(), 2);

        // 也验证相同带字面量规则不会触发 Unused 警告
        let _ = (LiteralCheck::WellTyped, clit("1", vocab::XSD_INTEGER));
    }

    #[test]
    fn owl_rl_many_distinct_literals_round2_collapses_seed_without_explosion() {
        let rules = owl_rl_rules(&RlConfig::default());
        let compiled = compile(rules).expect("compile owl rl");
        let limits = MaterializeLimits::default();
        let mut base = vec![
            Quad::triple(
                Term::NamedNode(nn("Grad")),
                vocab::nn(vocab::RDFS_SUBCLASSOF),
                Term::NamedNode(nn("Person")),
            ),
            Quad::triple(
                Term::NamedNode(nn("Person")),
                vocab::nn(vocab::RDFS_SUBCLASSOF),
                Term::NamedNode(nn("Agent")),
            ),
        ];
        for i in 0..60usize {
            base.push(Quad::triple(
                Term::NamedNode(nn(&format!("s{i}"))),
                vocab::nn(vocab::RDF_TYPE),
                Term::NamedNode(nn("Grad")),
            ));
            base.push(Quad::triple(
                Term::NamedNode(nn(&format!("s{i}"))),
                nn("tag"),
                simple_lit(format!("v{i}")),
            ));
        }
        let (res, mut hot_store, mut interner) =
            run_ids(&base, &compiled, false, &limits, true).expect("run 60 literals");
        let diff_cnt = res
            .derived
            .iter()
            .filter(|q| q.p == vocab::nn(vocab::OWL_DIFFERENTFROM))
            .count();
        assert_eq!(diff_cnt, 60 * 59);
        assert_eq!(res.stats.conflicts, 0);

        let mut derived_so_far = res.derived.len();
        for k in 0..5usize {
            let (inc, _, _, _) = run_incremental_ids(
                &mut hot_store,
                &mut interner,
                &[Quad::triple(
                    Term::NamedNode(nn(&format!("inc{k}"))),
                    vocab::nn(vocab::RDF_TYPE),
                    Term::NamedNode(nn("Grad")),
                )],
                derived_so_far,
                &compiled,
                false,
                &limits,
            )
            .expect("inc non-lit");
            derived_so_far += inc.len();
            assert!(inc.contains(&Quad::triple(
                Term::NamedNode(nn(&format!("inc{k}"))),
                vocab::nn(vocab::RDF_TYPE),
                Term::NamedNode(nn("Agent")),
            )));
        }
    }
}
