//! Schema `rdfs:subClassOf` in-memory closure & data-only SHACL commit admission gate (`WP-P1-1`).

use crate::codec::{extract_turtle_prefixes, plain_literal, term_identity};
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_spi::{
    schema_graph_iri, MechanismBundle, ObservabilityLevel, PrefixMap, SpiError, SpiResult,
    COG_ABOUT, COG_ABOUT_PREDICATE, COG_CLAIM, COG_NS, COG_OBSERVABILITY, COG_VISIBLE_TO,
    COG_WORLD_TRUTH, RDFS_SUBCLASS_OF, RDF_TYPE, SYS_URN_PREFIX, WORLD_PREFIX_DECL,
    WORLD_PREFIX_IRI, WORLD_PREFIX_NAME,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const SH_NS: &str = "http://www.w3.org/ns/shacl#";
const SH_TARGET_CLASS: &str = "http://www.w3.org/ns/shacl#targetClass";
const SH_PROPERTY: &str = "http://www.w3.org/ns/shacl#property";
const SH_PATH: &str = "http://www.w3.org/ns/shacl#path";
const COG_OBS_SHACL_FLAG: &str = "urn:rena:cognition:observabilityV1Shacl";
const MAX_SUBCLASS_EDGES: usize = 4096;

/// Superclass IRI -> closed set of subclass IRIs derived in-memory from `:schema`.
pub(crate) type SubclassMap = BTreeMap<String, BTreeSet<String>>;

pub(crate) struct InMemoryShaclSnapshot {
    pub(crate) triples: Vec<Quad>,
}

impl Graph for InMemoryShaclSnapshot {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let s = s.cloned();
        let p = p.cloned();
        let o = o.cloned();
        Box::new(
            self.triples
                .iter()
                .filter(move |q| {
                    s.as_ref().is_none_or(|x| &q.s == x)
                        && p.as_ref().is_none_or(|x| &q.p == x)
                        && o.as_ref().is_none_or(|x| &q.o == x)
                })
                .cloned(),
        )
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        Box::new(std::iter::empty())
    }

    fn len(&self) -> usize {
        self.triples.len()
    }
}

pub(crate) fn is_prefix_decl_quad(q: &Quad) -> bool {
    matches!(q.p.0.as_str(), WORLD_PREFIX_NAME | WORLD_PREFIX_IRI)
        || (q.p.0 == RDF_TYPE && term_identity(&q.o) == WORLD_PREFIX_DECL)
}

fn is_sys_term(term: &Term) -> bool {
    match term {
        Term::NamedNode(n) => n.0.starts_with(SYS_URN_PREFIX),
        _ => false,
    }
}

/// Computes in-memory transitive `rdfs:subClassOf` closure from `urn:rena:world:{world}:schema`.
pub(crate) fn compute_schema_subclass_closure<G: Graph>(
    g: &G,
    world: &str,
) -> (SubclassMap, Vec<Quad>) {
    let schema_gn = NamedNode::new(schema_graph_iri(world));
    let schema_quads: Vec<Quad> = g.quads_in_graph(&schema_gn, None, None, None).collect();
    compute_subclass_closure_from_quads(&schema_quads)
}

pub(crate) fn compute_subclass_closure_from_quads(
    schema_quads: &[Quad],
) -> (SubclassMap, Vec<Quad>) {
    let mut direct_parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for q in schema_quads {
        if q.p.0 == RDFS_SUBCLASS_OF {
            if let (Term::NamedNode(sub), Term::NamedNode(sup)) = (&q.s, &q.o) {
                direct_parents
                    .entry(sub.0.clone())
                    .or_default()
                    .insert(sup.0.clone());
            }
        }
    }

    let mut super_to_subs: SubclassMap = BTreeMap::new();
    let mut closed_quads = Vec::new();
    let sub_pred = NamedNode::new(RDFS_SUBCLASS_OF);

    for start in direct_parents.keys() {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(start.clone());
        if let Some(ps) = direct_parents.get(start) {
            for p in ps {
                if visited.insert(p.clone()) {
                    queue.push_back(p.clone());
                }
            }
        }
        let mut ancestors = BTreeSet::new();
        while let Some(cur) = queue.pop_front() {
            ancestors.insert(cur.clone());
            if let Some(nexts) = direct_parents.get(&cur) {
                for nx in nexts {
                    if visited.insert(nx.clone()) {
                        queue.push_back(nx.clone());
                    }
                }
            }
        }
        for sup in ancestors {
            if closed_quads.len() >= MAX_SUBCLASS_EDGES {
                break;
            }
            super_to_subs
                .entry(sup.clone())
                .or_default()
                .insert(start.clone());
            closed_quads.push(Quad::triple(
                Term::NamedNode(NamedNode::new(start)),
                sub_pred.clone(),
                Term::NamedNode(NamedNode::new(sup)),
            ));
        }
    }
    (super_to_subs, closed_quads)
}

pub(crate) fn schema_has_shacl_shapes(schema_quads: &[Quad]) -> bool {
    schema_quads.iter().any(|q| {
        if is_prefix_decl_quad(q) {
            return false;
        }
        if q.p.0.starts_with(SH_NS) {
            return true;
        }
        if q.p.0 == RDF_TYPE {
            let oid = term_identity(&q.o);
            return oid.starts_with(SH_NS);
        }
        false
    })
}

/// Structured SHACL violation item extracted from `:schema` evaluation.
#[derive(Debug, Clone)]
pub(crate) struct ShaclViolation {
    pub(crate) focus_node: Term,
    pub(crate) component: String,
    pub(crate) message: String,
}

fn parse_obs_level_term(o: &Term) -> Option<ObservabilityLevel> {
    match o {
        Term::NamedNode(n) => ObservabilityLevel::from_token(&n.0),
        Term::Literal(l) => ObservabilityLevel::from_token(&l.lexical),
        _ => None,
    }
}

fn collect_obs_rules(
    schema_quads: &[Quad],
    mechanisms: Option<&MechanismBundle>,
    prefixes: &PrefixMap,
) -> Vec<(Option<String>, String, ObservabilityLevel)> {
    let (mut node_cls, mut prop_cls, mut shape_paths) = (
        BTreeMap::<Term, Vec<String>>::new(),
        BTreeMap::<Term, Vec<String>>::new(),
        BTreeMap::<Term, Vec<String>>::new(),
    );
    for q in schema_quads {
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
    for q in schema_quads {
        if q.p.0 == SH_PROPERTY {
            if let Some(cs) = node_cls.get(&q.s) {
                prop_cls
                    .entry(q.o.clone())
                    .or_default()
                    .extend(cs.iter().cloned());
            }
        }
    }
    let mut rules = Vec::new();
    for q in schema_quads {
        if q.p.0 != COG_OBSERVABILITY {
            continue;
        }
        let Some(lvl) = parse_obs_level_term(&q.o) else {
            continue;
        };
        if let Some(paths) = shape_paths.get(&q.s) {
            let cs = prop_cls.get(&q.s).or_else(|| node_cls.get(&q.s));
            for p in paths {
                match cs {
                    Some(list) if !list.is_empty() => {
                        for c in list {
                            rules.push((Some(c.clone()), p.clone(), lvl));
                        }
                    }
                    _ => rules.push((None, p.clone(), lvl)),
                }
            }
        } else if let Term::NamedNode(pred) = &q.s {
            rules.push((None, pred.0.clone(), lvl));
        }
    }
    if let Some(bundle) = mechanisms {
        for r in &bundle.observability {
            rules.push((
                r.target_class.as_ref().map(|c| prefixes.expand(c)),
                prefixes.expand(&r.predicate),
                r.level,
            ));
        }
    }
    rules
}

fn collect_observability_rule_violations(
    schema_quads: &[Quad],
    subclass_map: &SubclassMap,
    candidate_triples: &BTreeSet<(Term, NamedNode, Term)>,
    mechanisms: Option<&MechanismBundle>,
    prefixes: &PrefixMap,
) -> Vec<ShaclViolation> {
    let mut out = Vec::new();
    let rules = collect_obs_rules(schema_quads, mechanisms, prefixes);
    let mut grouped: BTreeMap<(Option<String>, String), BTreeSet<ObservabilityLevel>> =
        BTreeMap::new();
    for (cls, pred, lvl) in &rules {
        grouped
            .entry((cls.clone(), pred.clone()))
            .or_default()
            .insert(*lvl);
    }
    for ((cls, pred), lvls) in grouped {
        if lvls.contains(&ObservabilityLevel::Public) && lvls.contains(&ObservabilityLevel::Private)
        {
            out.push(ShaclViolation {
                focus_node: Term::NamedNode(NamedNode::new(cls.unwrap_or_else(|| pred.clone()))),
                component: "urn:rena:shacl:ObservabilityConflictConstraint".into(),
                message: format!("contradictory Public and Private observability for '{pred}'"),
            });
        }
    }
    let (mut claims, mut visible_to) = (BTreeSet::new(), BTreeSet::new());
    let (mut subj_types, mut abouts, mut about_preds) = (
        BTreeMap::<String, BTreeSet<String>>::new(),
        BTreeMap::<String, Vec<String>>::new(),
        BTreeMap::<String, Vec<String>>::new(),
    );
    let claim_subs = subclass_map.get(COG_CLAIM);
    for (s, p, o) in candidate_triples {
        let sid = term_identity(s);
        if p.0 == RDF_TYPE {
            let oid = prefixes.expand(&term_identity(o));
            subj_types
                .entry(sid.clone())
                .or_default()
                .insert(oid.clone());
            if oid == COG_CLAIM || claim_subs.is_some_and(|subs| subs.contains(&oid)) {
                claims.insert(sid);
            }
        } else if p.0 == COG_VISIBLE_TO {
            visible_to.insert(sid);
        } else if p.0 == COG_ABOUT {
            abouts
                .entry(sid)
                .or_default()
                .push(prefixes.expand(&term_identity(o)));
        } else if p.0 == COG_ABOUT_PREDICATE {
            about_preds
                .entry(sid)
                .or_default()
                .push(prefixes.expand(&term_identity(o)));
        }
    }
    for (s, p, _) in candidate_triples {
        if p.0 == COG_WORLD_TRUTH && !claims.contains(&term_identity(s)) {
            out.push(ShaclViolation {
                focus_node: s.clone(),
                component: "urn:rena:shacl:ClaimWorldTruthConstraint".into(),
                message: "cog:worldTruth requires subject rdf:type cog:Claim".into(),
            });
        }
    }
    let strict = mechanisms.is_some_and(|m| m.observability_v1_shacl)
        || schema_quads.iter().any(|q| {
            q.p.0 == COG_OBS_SHACL_FLAG
                && matches!(&q.o, Term::Literal(l) if l.lexical.eq_ignore_ascii_case("true"))
        });
    if strict {
        let (mut backed_s, mut backed_sp) = (BTreeSet::new(), BTreeSet::new());
        for c in &claims {
            for t in abouts.get(c).into_iter().flatten() {
                match about_preds.get(c) {
                    Some(ps) if !ps.is_empty() => {
                        for pr in ps {
                            backed_sp.insert((t.clone(), pr.clone()));
                        }
                    }
                    _ => {
                        backed_s.insert(t.clone());
                    }
                }
            }
        }
        for (s, p, _) in candidate_triples {
            if is_sys_term(s)
                || p.0.starts_with(SYS_URN_PREFIX)
                || p.0.starts_with(COG_NS)
                || p.0 == RDF_TYPE
                || p.0 == RDFS_SUBCLASS_OF
            {
                continue;
            }
            let sid = term_identity(s);
            let st = subj_types.get(&sid);
            let eff = rules
                .iter()
                .filter(|(tcls, rp, _)| {
                    rp == &p.0
                        && tcls.as_ref().is_none_or(|c| {
                            st.is_some_and(|m| {
                                m.contains(c)
                                    || subclass_map
                                        .get(c)
                                        .is_some_and(|subs| m.iter().any(|x| subs.contains(x)))
                            })
                        })
                })
                .map(|x| x.2)
                .max();
            if eff == Some(ObservabilityLevel::Private)
                && !visible_to.contains(&sid)
                && !backed_s.contains(&sid)
                && !backed_sp.contains(&(sid.clone(), p.0.clone()))
            {
                out.push(ShaclViolation {
                    focus_node: s.clone(),
                    component: "urn:rena:shacl:PrivateObservabilityBackingConstraint".into(),
                    message: format!("private predicate '{}' on '{}' requires cog:Claim or cog:visibleTo backing", p.0, sid),
                });
            }
        }
    }
    out
}

/// Evaluates `candidate_triples` against data SHACL shapes in `:schema`, returning structured violations.
///
/// Exempts `urn:rena:sys:*` delay internals and P0-P1 `:branch:{b}:schema` mechanism JSON (`DEC-004`).
pub(crate) fn collect_shacl_violations<G: Graph>(
    g: &G,
    world: &str,
    candidate_triples: &BTreeSet<(Term, NamedNode, Term)>,
) -> SpiResult<Vec<ShaclViolation>> {
    let schema_gn = NamedNode::new(schema_graph_iri(world));
    let schema_quads: Vec<Quad> = g
        .quads_in_graph(&schema_gn, None, None, None)
        .filter(|q| !is_prefix_decl_quad(q))
        .collect();
    if schema_quads.is_empty() || !schema_has_shacl_shapes(&schema_quads) {
        return Ok(Vec::new());
    }

    let shapes = ShapesGraph::from_quads(&schema_quads)
        .map_err(|e| SpiError::ParseError(format!("invalid world schema SHACL shapes: {e}")))?;
    if shapes.shapes().is_empty() {
        return Ok(Vec::new());
    }

    let (_, subclass_quads) = compute_subclass_closure_from_quads(&schema_quads);
    let mut data_triples = Vec::with_capacity(candidate_triples.len() + subclass_quads.len());
    for (s, p, o) in candidate_triples {
        if is_sys_term(s) || is_sys_term(o) || p.0.starts_with(SYS_URN_PREFIX) {
            continue;
        }
        data_triples.push(Quad::triple(s.clone(), p.clone(), o.clone()));
    }
    data_triples.extend(subclass_quads);

    let data_snap = InMemoryShaclSnapshot {
        triples: data_triples,
    };
    let report = CoreValidator::new()
        .validate(&data_snap, &shapes)
        .map_err(|e| SpiError::AdmissionDenied(format!("SHACL evaluation failed: {e}")))?;

    if !report.has_violation && (report.conforms || report.results.is_empty()) {
        return Ok(Vec::new());
    }

    Ok(report
        .results
        .into_iter()
        .map(|r| ShaclViolation {
            focus_node: r.focus_node,
            component: r.source_constraint_component.0,
            message: r
                .messages
                .first()
                .map(|m| m.lexical.clone())
                .unwrap_or_else(|| "constraint violated".to_string()),
        })
        .collect())
}

/// Validates candidate branch `:state` triples against data SHACL shapes and `observability v1` rules.
pub(crate) fn validate_state_and_observability_shacl<G: Graph>(
    g: &G,
    world: &str,
    candidate_triples: &BTreeSet<(Term, NamedNode, Term)>,
    mechanisms: Option<&MechanismBundle>,
    prefixes: &PrefixMap,
) -> SpiResult<()> {
    let mut violations = collect_shacl_violations(g, world, candidate_triples)?;
    let schema_gn = NamedNode::new(schema_graph_iri(world));
    let schema_quads: Vec<Quad> = g
        .quads_in_graph(&schema_gn, None, None, None)
        .filter(|q| !is_prefix_decl_quad(q))
        .collect();
    let (subclass_map, _) = compute_subclass_closure_from_quads(&schema_quads);
    violations.extend(collect_observability_rule_violations(
        &schema_quads,
        &subclass_map,
        candidate_triples,
        mechanisms,
        prefixes,
    ));
    format_shacl_result(&violations)
}

pub(crate) fn format_shacl_result(violations: &[ShaclViolation]) -> SpiResult<()> {
    if violations.is_empty() {
        return Ok(());
    }
    let count = violations.len();
    let mut lines: Vec<String> = violations
        .iter()
        .take(5)
        .map(|r| {
            let focus = term_identity(&r.focus_node);
            format!("{focus} ({}): {}", r.component, r.message)
        })
        .collect();
    lines.sort();
    Err(SpiError::AdmissionDenied(format!(
        "SHACL data validation failed ({count} violation(s)): {}",
        lines.join("; ")
    )))
}

/// Replaces non-prefix triples in `urn:rena:world:{world}:schema` from Turtle bytes (SHACL + RDFS).
pub(crate) fn replace_schema_turtle_tx<D: Dataset>(
    dataset: &D,
    world: &str,
    ttl_bytes: &[u8],
) -> SpiResult<()> {
    let ttl_str = std::str::from_utf8(ttl_bytes)
        .map_err(|e| SpiError::ParseError(format!("non-utf8 schema turtle: {e}")))?;
    let prefixes = extract_turtle_prefixes(ttl_str);
    let mut parsed_quads = Vec::new();
    for item in TurtleParser.parse(ttl_bytes) {
        parsed_quads.push(
            item.map_err(|e| SpiError::ParseError(format!("schema turtle parse error: {e}")))?,
        );
    }

    let schema_gn = NamedNode::new(schema_graph_iri(world));
    let g = dataset
        .default_graph()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    let existing: Vec<Quad> = g.quads_in_graph(&schema_gn, None, None, None).collect();
    drop(g);

    // Pre-validate shapes syntax & observability conflict rules before beginning write transaction.
    if schema_has_shacl_shapes(&parsed_quads) {
        let _ = ShapesGraph::from_quads(&parsed_quads)
            .map_err(|e| SpiError::ParseError(format!("invalid SHACL schema shapes: {e}")))?;
    }
    let empty_triples = BTreeSet::new();
    let conflict_v = collect_observability_rule_violations(
        &parsed_quads,
        &BTreeMap::new(),
        &empty_triples,
        None,
        &prefixes,
    );
    format_shacl_result(&conflict_v)?;

    let mut tx = dataset
        .begin_write()
        .map_err(|e| SpiError::Storage(e.to_string()))?;
    let _ = tx.create_graph(&schema_gn);
    for q in existing {
        if !is_prefix_decl_quad(&q) {
            let _ = tx.remove(&q);
        }
    }
    let mut prefix_map = PrefixMap::default();
    for (k, v) in prefixes.prefixes {
        prefix_map.insert(k, v);
    }
    for q in crate::codec::encode_prefix_quads(world, &schema_gn, &prefix_map) {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    for mut q in parsed_quads {
        q.g = Some(schema_gn.clone());
        if let Term::Literal(ref mut lit) = q.o {
            let _ = plain_literal("");
            lit.canonicalize();
        }
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
    Ok(())
}
