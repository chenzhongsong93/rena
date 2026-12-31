//! Generic static `observability v1` resolver for `rena-world-epistemic` (`WP-P2-2a` / `#124`).

use rena_rdf::term::Term;
use rena_world_spi::{
    ObservabilityLevel, PrefixMap, WorldView, COG_OBSERVABILITY, RDFS_SUBCLASS_OF,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const SH_TARGET_CLASS: &str = "http://www.w3.org/ns/shacl#targetClass";
const SH_PROPERTY: &str = "http://www.w3.org/ns/shacl#property";
const SH_PATH: &str = "http://www.w3.org/ns/shacl#path";

/// Compiled in-memory index of static predicate/class observability rules + `rdfs:subClassOf` closure.
#[derive(Debug, Default)]
pub(crate) struct ObservabilityIndex {
    rules_by_pred: BTreeMap<String, Vec<(Option<String>, ObservabilityLevel)>>,
    super_to_subs: BTreeMap<String, BTreeSet<String>>,
}

impl ObservabilityIndex {
    pub(crate) fn from_view(view: &dyn WorldView) -> Self {
        let schema_quads = view.schema_quads();
        let prefixes = view.prefixes();
        let mut direct_parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut node_cls: BTreeMap<Term, Vec<String>> = BTreeMap::new();
        let mut prop_cls: BTreeMap<Term, Vec<String>> = BTreeMap::new();
        let mut shape_paths: BTreeMap<Term, Vec<String>> = BTreeMap::new();

        for q in &schema_quads {
            if let (Term::NamedNode(sub), Term::NamedNode(sup)) = (&q.s, &q.o) {
                if q.p.0 == RDFS_SUBCLASS_OF {
                    direct_parents
                        .entry(sub.0.clone())
                        .or_default()
                        .insert(sup.0.clone());
                }
            }
            if let Term::NamedNode(n) = &q.o {
                if q.p.0 == SH_TARGET_CLASS {
                    node_cls.entry(q.s.clone()).or_default().push(n.0.clone());
                } else if q.p.0 == SH_PATH {
                    shape_paths
                        .entry(q.s.clone())
                        .or_default()
                        .push(n.0.clone());
                }
            }
        }
        for q in &schema_quads {
            if q.p.0 == SH_PROPERTY {
                if let Some(cs) = node_cls.get(&q.s) {
                    prop_cls
                        .entry(q.o.clone())
                        .or_default()
                        .extend(cs.iter().cloned());
                }
            }
        }

        let mut rules_by_pred: BTreeMap<String, Vec<(Option<String>, ObservabilityLevel)>> =
            BTreeMap::new();
        for q in &schema_quads {
            if q.p.0 != COG_OBSERVABILITY {
                continue;
            }
            let Some(lvl) = parse_lvl(prefixes, &q.o) else {
                continue;
            };
            if let Some(paths) = shape_paths.get(&q.s) {
                let cs = prop_cls.get(&q.s).or_else(|| node_cls.get(&q.s));
                for p in paths {
                    let e = rules_by_pred.entry(p.clone()).or_default();
                    match cs {
                        Some(list) if !list.is_empty() => {
                            for c in list {
                                e.push((Some(c.clone()), lvl));
                            }
                        }
                        _ => e.push((None, lvl)),
                    }
                }
            } else if let Term::NamedNode(pred) = &q.s {
                rules_by_pred
                    .entry(pred.0.clone())
                    .or_default()
                    .push((None, lvl));
            }
        }
        if let Some(bundle) = view.mechanisms() {
            for r in &bundle.observability {
                let cls = r.target_class.as_ref().map(|c| prefixes.expand(c));
                rules_by_pred
                    .entry(prefixes.expand(&r.predicate))
                    .or_default()
                    .push((cls, r.level));
            }
        }

        let super_to_subs = compute_subclass_closure(&direct_parents);
        Self {
            rules_by_pred,
            super_to_subs,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rules_by_pred.is_empty()
    }

    /// Evaluates most-restrictive matching static observability tier for `(subject_types, pred_iri)`.
    pub(crate) fn level_for(
        &self,
        subject_types: Option<&BTreeSet<String>>,
        pred_iri: &str,
    ) -> Option<ObservabilityLevel> {
        let rules = self.rules_by_pred.get(pred_iri)?;
        rules
            .iter()
            .filter(|(tcls, _)| match tcls {
                None => true,
                Some(cls) => subject_types.is_some_and(|st| {
                    st.contains(cls)
                        || self
                            .super_to_subs
                            .get(cls)
                            .is_some_and(|subs| st.iter().any(|x| subs.contains(x)))
                }),
            })
            .map(|(_, lvl)| *lvl)
            .max()
    }
}

fn parse_lvl(prefixes: &PrefixMap, term: &Term) -> Option<ObservabilityLevel> {
    match term {
        Term::NamedNode(n) => ObservabilityLevel::from_token(&n.0),
        Term::Literal(l) => ObservabilityLevel::from_token(&prefixes.expand(&l.lexical)),
        _ => None,
    }
}

fn compute_subclass_closure(
    direct_parents: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for start in direct_parents.keys() {
        let mut seen = BTreeSet::from([start.clone()]);
        let mut q = VecDeque::new();
        if let Some(ps) = direct_parents.get(start) {
            for p in ps {
                if seen.insert(p.clone()) {
                    q.push_back(p.clone());
                }
            }
        }
        while let Some(cur) = q.pop_front() {
            out.entry(cur.clone()).or_default().insert(start.clone());
            if let Some(ps) = direct_parents.get(&cur) {
                for nx in ps {
                    if seen.insert(nx.clone()) {
                        q.push_back(nx.clone());
                    }
                }
            }
        }
    }
    out
}
