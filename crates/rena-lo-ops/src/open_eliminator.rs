//! Living Ontology v2 `OP4` 无手写 SHACL 三阶冲突消解与纯 RDF 本体语义索引（Wave 3）。
//!
//! 严格遵循 Carbon 终审裁决：
//! - **B3**：`DefaultConflictEliminator` 仅消费正典四元组，绝不混入 `:open_facts`；
//! - **C1**：显式 `owl:sameAs` 等价类成员免除 `FunctionalProperty` / `InverseFunctionalProperty` 误杀。

use rena_lo_spi::lo_contract::{AblationSpec, JsonTerm, JsonTripleTerm};
use rena_lo_spi::rmeta_vocab::{
    RMETA_FALSE, RMETA_PERSPECTIVAL, RMETA_VALID_FROM, RMETA_VALID_UNTIL, RMETA_WORLD_TRUTH,
};
use rena_lo_spi::wave3_contract::{
    CollapseMenuDto, EliminatedCandidateDto, OpenLifecycleStatus, OpenSlotRecord,
};
use rena_rdf::term::{Quad, Term};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDFS_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_SUBPROPERTY_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const OWL_FUNCTIONAL_PROP: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
const OWL_INV_FUNCTIONAL_PROP: &str = "http://www.w3.org/2002/07/owl#InverseFunctionalProperty";
const OWL_DISJOINT_WITH: &str = "http://www.w3.org/2002/07/owl#disjointWith";
const OWL_ALL_DISJOINT_CLASSES: &str = "http://www.w3.org/2002/07/owl#AllDisjointClasses";
const OWL_MEMBERS: &str = "http://www.w3.org/2002/07/owl#members";
const OWL_SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";
const SH_NODE_SHAPE: &str = "http://www.w3.org/ns/shacl#NodeShape";
const SH_PROPERTY: &str = "http://www.w3.org/ns/shacl#property";
const SH_PATH: &str = "http://www.w3.org/ns/shacl#path";
const SH_CLASS: &str = "http://www.w3.org/ns/shacl#class";
const SH_MAX_COUNT: &str = "http://www.w3.org/ns/shacl#maxCount";
const SH_IN: &str = "http://www.w3.org/ns/shacl#in";

#[derive(Debug, Clone, Default)]
pub struct MetaOntologyIndex {
    pub declared_predicates: BTreeSet<String>,
    pub functional_properties: BTreeSet<String>,
    pub inverse_functional_properties: BTreeSet<String>,
    pub disjoint_class_pairs: BTreeSet<(String, String)>,
    pub subclass_parents: BTreeMap<String, BTreeSet<String>>,
    pub property_ranges: BTreeMap<String, BTreeSet<String>>,
    pub property_allowed_in: BTreeMap<String, BTreeSet<String>>,
    pub perspectival_targets: BTreeSet<String>,
    pub shape_windows: BTreeMap<Term, (u64, Option<u64>, Option<String>)>,
    pub prop_to_parent_shapes: BTreeMap<String, BTreeSet<String>>,
}

impl MetaOntologyIndex {
    pub fn from_epoch_quads(quads: &[Quad]) -> Self {
        let mut by_subj: BTreeMap<String, Vec<&Quad>> = BTreeMap::new();
        for q in quads {
            by_subj.entry(lo_term_key(&q.s)).or_default().push(q);
        }
        let mut idx = Self::default();
        let (mut node_shapes, mut all_disjoint_nodes) = (BTreeSet::new(), Vec::new());

        for q in quads {
            if let Term::NamedNode(sn) = &q.s {
                if q.p.0 == RDF_TYPE {
                    if let Term::NamedNode(on) = &q.o {
                        if matches!(
                            on.0.as_str(),
                            OWL_FUNCTIONAL_PROP
                                | OWL_INV_FUNCTIONAL_PROP
                                | "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property"
                                | "http://www.w3.org/2002/07/owl#ObjectProperty"
                                | "http://www.w3.org/2002/07/owl#DatatypeProperty"
                        ) {
                            idx.declared_predicates.insert(sn.0.clone());
                        }
                        if on.0 == OWL_FUNCTIONAL_PROP {
                            idx.functional_properties.insert(sn.0.clone());
                        }
                        if on.0 == OWL_INV_FUNCTIONAL_PROP {
                            idx.inverse_functional_properties.insert(sn.0.clone());
                        }
                        if on.0 == SH_NODE_SHAPE {
                            node_shapes.insert(q.s.clone());
                        }
                        if on.0 == OWL_ALL_DISJOINT_CLASSES {
                            all_disjoint_nodes.push(q.s.clone());
                        }
                    }
                }
                if matches!(
                    q.p.0.as_str(),
                    RDFS_SUBPROPERTY_OF | RDFS_DOMAIN | RDFS_RANGE
                ) {
                    idx.declared_predicates.insert(sn.0.clone());
                }
                if q.p.0 == RDFS_SUBCLASS_OF {
                    if let Term::NamedNode(on) = &q.o {
                        idx.subclass_parents
                            .entry(sn.0.clone())
                            .or_default()
                            .insert(on.0.clone());
                    }
                } else if q.p.0 == RDFS_RANGE {
                    if let Term::NamedNode(on) = &q.o {
                        idx.property_ranges
                            .entry(sn.0.clone())
                            .or_default()
                            .insert(on.0.clone());
                    }
                } else if q.p.0 == OWL_DISJOINT_WITH {
                    if let Term::NamedNode(on) = &q.o {
                        insert_sym_pair(&mut idx.disjoint_class_pairs, &sn.0, &on.0);
                    }
                } else if q.p.0 == RMETA_PERSPECTIVAL
                    && matches!(&q.o, Term::Literal(l) if l.lexical.eq_ignore_ascii_case("true"))
                {
                    idx.perspectival_targets.insert(sn.0.clone());
                }
            }
            if q.p.0 == SH_PATH {
                if let Term::NamedNode(pn) = &q.o {
                    idx.declared_predicates.insert(pn.0.clone());
                }
            }
            if q.p.0.starts_with("http://www.w3.org/ns/shacl#target") {
                node_shapes.insert(q.s.clone());
            }
            if q.p.0 == SH_PROPERTY {
                idx.prop_to_parent_shapes
                    .entry(lo_term_key(&q.o))
                    .or_default()
                    .insert(clean_iri(&q.s));
            }
        }

        for dc in all_disjoint_nodes {
            if let Some(sq) = by_subj.get(&lo_term_key(&dc)) {
                for q in sq.iter().filter(|q| q.p.0 == OWL_MEMBERS) {
                    let items: Vec<String> = expand_rdf_list(&by_subj, &q.o)
                        .into_iter()
                        .filter_map(|t| match t {
                            Term::NamedNode(n) => Some(n.0),
                            _ => None,
                        })
                        .collect();
                    for (i, a) in items.iter().enumerate() {
                        for b in items.iter().skip(i + 1) {
                            insert_sym_pair(&mut idx.disjoint_class_pairs, a, b);
                        }
                    }
                }
            }
        }

        for sq in by_subj.values() {
            let Some(p_iri) = sq.iter().find_map(|q| match (&q.p.0, &q.o) {
                (p, Term::NamedNode(n)) if p == SH_PATH => Some(n.0.clone()),
                _ => None,
            }) else {
                continue;
            };
            for q in sq {
                if q.p.0 == SH_MAX_COUNT && lo_parse_uint(&q.o) == Some(1) {
                    idx.functional_properties.insert(p_iri.clone());
                } else if q.p.0 == SH_CLASS {
                    if let Term::NamedNode(c) = &q.o {
                        idx.property_ranges
                            .entry(p_iri.clone())
                            .or_default()
                            .insert(c.0.clone());
                    }
                } else if q.p.0 == SH_IN {
                    let allowed = idx.property_allowed_in.entry(p_iri.clone()).or_default();
                    for t in expand_rdf_list(&by_subj, &q.o) {
                        allowed.insert(lo_term_key(&t));
                    }
                }
            }
        }

        for ns in node_shapes {
            let Some(sq) = by_subj.get(&lo_term_key(&ns)) else {
                continue;
            };
            let vf = sq
                .iter()
                .find_map(|q| {
                    (q.p.0 == RMETA_VALID_FROM)
                        .then(|| lo_parse_uint(&q.o))
                        .flatten()
                })
                .unwrap_or(0);
            let vu = sq.iter().find_map(|q| {
                (q.p.0 == RMETA_VALID_UNTIL)
                    .then(|| lo_parse_uint(&q.o))
                    .flatten()
            });
            let path = sq.iter().find_map(|q| {
                (q.p.0 == SH_PROPERTY).then_some(()).and_then(|()| {
                    by_subj.get(&lo_term_key(&q.o)).and_then(|psq| {
                        psq.iter().find_map(|pq| match (&pq.p.0, &pq.o) {
                            (p, Term::NamedNode(pn)) if p == SH_PATH => Some(pn.0.clone()),
                            _ => None,
                        })
                    })
                })
            });
            idx.shape_windows.insert(ns, (vf, vu, path));
        }
        idx
    }
}

pub struct DefaultConflictEliminator;

impl DefaultConflictEliminator {
    /// Carbon B3：`base_quads` 严格只含正典；Carbon C1：`owl:sameAs` 等价豁免
    pub fn evaluate_slot(
        slot: &OpenSlotRecord,
        base_quads: &[Quad],
        index: &MetaOntologyIndex,
        ablation: &AblationSpec,
    ) -> (CollapseMenuDto, OpenLifecycleStatus) {
        if ablation.disable_default_conflict_eliminator {
            let status = if slot.status == OpenLifecycleStatus::Collapsed {
                OpenLifecycleStatus::Collapsed
            } else {
                slot.status
            };
            let menu = CollapseMenuDto {
                slot_iri: slot.slot_iri.clone(),
                about: slot.about.clone(),
                on_property: slot.on_property.clone(),
                status,
                keep_open: slot.keep_open,
                remaining_candidates: slot.candidates.clone(),
                eliminated_candidates: Vec::new(),
                elimination_ratio_bp: 0,
                forced: matches!(
                    status,
                    OpenLifecycleStatus::Forced | OpenLifecycleStatus::Contradicted
                ),
                exhausted: status == OpenLifecycleStatus::Contradicted,
                entangled_with: slot.entangled_with.clone(),
            };
            return (menu, status);
        }

        let about_term = slot.about.to_rdf_term().ok();
        let same_map = build_same_as_map(base_quads);
        let types_map = build_entity_types(base_quads, &index.subclass_parents);
        let false_triples = collect_world_false_triples(base_quads);
        let (mut existing_for_slot, mut reverse_holders) =
            (Vec::new(), BTreeMap::<String, Vec<Term>>::new());
        if let Some(ref at) = about_term {
            for q in base_quads.iter().filter(|q| q.p.0 == slot.on_property) {
                if &q.s == at {
                    existing_for_slot.push(q.o.clone());
                }
                reverse_holders
                    .entry(lo_term_key(&q.o))
                    .or_default()
                    .push(q.s.clone());
            }
        }
        let is_func = index.functional_properties.contains(&slot.on_property);
        let is_inv_func = index
            .inverse_functional_properties
            .contains(&slot.on_property);
        let ranges = index.property_ranges.get(&slot.on_property);
        let allowed_in = index.property_allowed_in.get(&slot.on_property);
        let (mut remaining, mut eliminated) = (Vec::new(), Vec::new());

        for cand in &slot.candidates {
            let Ok(ct) = cand.to_rdf_term() else {
                continue;
            };
            let ckey = lo_term_key(&ct);
            let mut reason: Option<(String, String, Option<JsonTripleTerm>)> = None;

            if is_func {
                if let Some(ex) = existing_for_slot
                    .iter()
                    .find(|e| !same_as_eq(&same_map, e, &ct))
                {
                    reason = Some((
                        "T1_FUNCTIONAL".into(),
                        "FUNCTIONAL_VALUE_EXISTS".into(),
                        Some(JsonTripleTerm {
                            s: slot.about.clone(),
                            p: slot.on_property.clone(),
                            o: JsonTerm::from_rdf_term(ex),
                        }),
                    ));
                }
            }
            if reason.is_none() && is_inv_func {
                if let (Some(ref at), Some(holders)) = (&about_term, reverse_holders.get(&ckey)) {
                    if let Some(other) = holders.iter().find(|h| !same_as_eq(&same_map, h, at)) {
                        reason = Some((
                            "T1_INV_FUNCTIONAL".into(),
                            "INVERSE_FUNCTIONAL_CONFLICT".into(),
                            Some(JsonTripleTerm {
                                s: JsonTerm::from_rdf_term(other),
                                p: slot.on_property.clone(),
                                o: cand.clone(),
                            }),
                        ));
                    }
                }
            }
            if reason.is_none() {
                if let (Some(req_ranges), Some(cand_types)) = (ranges, types_map.get(&ckey)) {
                    'outer: for r in req_ranges {
                        for ct_iri in cand_types {
                            if index
                                .disjoint_class_pairs
                                .contains(&(r.clone(), ct_iri.clone()))
                            {
                                reason = Some((
                                    "T2_DISJOINT_CLASS".into(),
                                    "DISJOINT_CLASS_CONFLICT".into(),
                                    Some(JsonTripleTerm {
                                        s: cand.clone(),
                                        p: RDF_TYPE.into(),
                                        o: JsonTerm::Iri {
                                            value: ct_iri.clone(),
                                        },
                                    }),
                                ));
                                break 'outer;
                            }
                        }
                    }
                }
            }
            if reason.is_none() && allowed_in.is_some_and(|a| !a.is_empty() && !a.contains(&ckey)) {
                reason = Some(("T2_SH_IN".into(), "NOT_IN_ALLOWED_SET".into(), None));
            }
            if reason.is_none()
                && about_term.as_ref().is_some_and(|at| {
                    false_triples.contains(&(
                        lo_term_key(at),
                        slot.on_property.clone(),
                        ckey.clone(),
                    ))
                })
            {
                reason = Some((
                    "T3_WORLD_FALSE".into(),
                    "EXPLICIT_WORLD_FALSE".into(),
                    Some(JsonTripleTerm {
                        s: slot.about.clone(),
                        p: slot.on_property.clone(),
                        o: cand.clone(),
                    }),
                ));
            }
            if let Some((tier, code, ev)) = reason {
                eliminated.push(EliminatedCandidateDto {
                    candidate: cand.clone(),
                    tier,
                    reason_code: code,
                    evidence_triple: ev,
                });
            } else {
                remaining.push(cand.clone());
            }
        }

        let (total, rem_len) = (slot.candidates.len(), remaining.len());
        let status = if slot.status == OpenLifecycleStatus::Collapsed {
            OpenLifecycleStatus::Collapsed
        } else if rem_len == 0 {
            OpenLifecycleStatus::Contradicted
        } else if rem_len < slot.keep_open {
            OpenLifecycleStatus::Forced
        } else {
            OpenLifecycleStatus::Active
        };
        let elimination_ratio_bp = if total == 0 {
            0
        } else {
            ((eliminated.len() as u64).saturating_mul(10_000) / (total as u64)) as u32
        };
        let menu = CollapseMenuDto {
            slot_iri: slot.slot_iri.clone(),
            about: slot.about.clone(),
            on_property: slot.on_property.clone(),
            status,
            keep_open: slot.keep_open,
            remaining_candidates: remaining,
            eliminated_candidates: eliminated,
            elimination_ratio_bp,
            forced: matches!(
                status,
                OpenLifecycleStatus::Forced | OpenLifecycleStatus::Contradicted
            ),
            exhausted: status == OpenLifecycleStatus::Contradicted,
            entangled_with: slot.entangled_with.clone(),
        };
        (menu, status)
    }
}

pub fn clean_iri(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        other => lo_term_key(other),
    }
}

pub fn lo_term_key(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => format!("iri:{}", n.0),
        Term::BlankNode(b) => format!("bnode:{b}"),
        Term::Literal(l) => format!(
            "lit:{}|{}|{}",
            l.lexical,
            l.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or(""),
            l.lang.as_deref().unwrap_or("")
        ),
        Term::Triple(tt) => format!(
            "triple:({}|{}|{})",
            lo_term_key(tt.s()),
            tt.p.0,
            lo_term_key(tt.o())
        ),
    }
}

pub fn lo_parse_uint(t: &Term) -> Option<u64> {
    if let Term::Literal(l) = t {
        l.lexical.trim().parse::<u64>().ok()
    } else {
        None
    }
}

fn insert_sym_pair(set: &mut BTreeSet<(String, String)>, a: &str, b: &str) {
    if a != b {
        set.insert((a.to_string(), b.to_string()));
        set.insert((b.to_string(), a.to_string()));
    }
}

fn expand_rdf_list(by_subj: &BTreeMap<String, Vec<&Quad>>, head: &Term) -> Vec<Term> {
    let (mut out, mut visited, mut cur) = (Vec::new(), HashSet::new(), head.clone());
    while !matches!(&cur, Term::NamedNode(n) if n.0 == RDF_NIL) {
        let k = lo_term_key(&cur);
        if !visited.insert(k.clone()) {
            break;
        }
        let Some(sq) = by_subj.get(&k) else { break };
        if let Some(first) = sq.iter().find(|q| q.p.0 == RDF_FIRST) {
            out.push(first.o.clone());
        }
        let Some(rest) = sq.iter().find(|q| q.p.0 == RDF_REST) else {
            break;
        };
        cur = rest.o.clone();
    }
    out
}

fn build_same_as_map(quads: &[Quad]) -> BTreeMap<String, BTreeSet<String>> {
    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for q in quads.iter().filter(|q| q.p.0 == OWL_SAME_AS) {
        let (ak, bk) = (lo_term_key(&q.s), lo_term_key(&q.o));
        if ak != bk {
            adj.entry(ak.clone()).or_default().insert(bk.clone());
            adj.entry(bk).or_default().insert(ak);
        }
    }
    let mut closure = BTreeMap::new();
    for start in adj.keys() {
        let (mut vis, mut queue) = (BTreeSet::new(), VecDeque::from([start.clone()]));
        while let Some(cur) = queue.pop_front() {
            if vis.insert(cur.clone()) {
                if let Some(neigh) = adj.get(&cur) {
                    queue.extend(neigh.iter().filter(|n| !vis.contains(*n)).cloned());
                }
            }
        }
        closure.insert(start.clone(), vis);
    }
    closure
}

fn same_as_eq(same_map: &BTreeMap<String, BTreeSet<String>>, a: &Term, b: &Term) -> bool {
    a == b
        || same_map
            .get(&lo_term_key(a))
            .is_some_and(|s| s.contains(&lo_term_key(b)))
}

fn build_entity_types(
    quads: &[Quad],
    subclass_parents: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for q in quads.iter().filter(|q| q.p.0 == RDF_TYPE) {
        if let Term::NamedNode(cn) = &q.o {
            let set = out.entry(lo_term_key(&q.s)).or_default();
            let mut stack = vec![cn.0.clone()];
            while let Some(cur) = stack.pop() {
                if set.insert(cur.clone()) {
                    if let Some(parents) = subclass_parents.get(&cur) {
                        stack.extend(parents.iter().cloned());
                    }
                }
            }
        }
    }
    out
}

fn collect_world_false_triples(quads: &[Quad]) -> BTreeSet<(String, String, String)> {
    let mut by_subj: BTreeMap<String, Vec<&Quad>> = BTreeMap::new();
    for q in quads {
        by_subj.entry(lo_term_key(&q.s)).or_default().push(q);
    }
    let mut out = BTreeSet::new();
    for sq in by_subj.values() {
        let is_false = sq.iter().any(|q| {
            q.p.0 == RMETA_WORLD_TRUTH && matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_FALSE)
        });
        if is_false {
            for q in sq.iter().filter(|q| q.p.0 == RDF_REIFIES) {
                if let Term::Triple(tt) = &q.o {
                    out.insert((lo_term_key(tt.s()), tt.p.0.clone(), lo_term_key(tt.o())));
                }
            }
        }
    }
    out
}
