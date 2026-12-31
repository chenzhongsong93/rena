//! Deterministic `EntityAliasIndex` for mapping aliases to canonical world IRIs (`DEC-012`).

use crate::branch_meta::load_cow_meta;
use crate::codec::{plain_literal, term_identity, ParsedRdfWorld};
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_spi::{
    sha256_hex, CognitionAssertion, PerspectiveSpec, PrefixMap, ScopedAliasEntry, SpiError,
    SpiResult, WorldStore, RDF_TYPE, WORLD_ALIAS_CANONICAL, WORLD_ALIAS_EVENT_ID,
    WORLD_ALIAS_MIN_CURSOR, WORLD_ALIAS_TEXT, WORLD_ALIAS_VISIBLE_TO, WORLD_SCOPED_ALIAS_TYPE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const RESERVED_ALIAS_NS: [&str; 7] = [
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
    "http://www.w3.org/2000/01/rdf-schema#",
    "http://www.w3.org/2001/XMLSchema#",
    "http://www.w3.org/ns/shacl#",
    "http://www.w3.org/ns/prov#",
    "http://www.w3.org/2002/07/owl#",
    "urn:rena:",
];

/// Predicate linking a canonical world entity IRI to one of its aliases inside `:aliases`.
pub const WORLD_ENTITY_ALIAS: &str = "urn:rena:world-vocab:entityAlias";

/// Named graph IRI storing entity aliases for a branch (`urn:rena:world:{w}:branch:{b}:aliases`).
pub fn branch_aliases_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:aliases")
}

/// Deterministic `BTreeMap`-backed index mapping alias strings to canonical entity IRIs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityAliasIndex {
    exact: BTreeMap<String, String>,
    folded: BTreeMap<String, String>,
    canonical_to_aliases: BTreeMap<String, BTreeSet<String>>,
}

impl EntityAliasIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, alias: &str, canonical: &str) -> SpiResult<()> {
        let a = alias.trim();
        let c = canonical.trim();
        if a.is_empty() || c.is_empty() {
            return Err(SpiError::ParseError(
                "entity alias and canonical IRI must be non-empty".into(),
            ));
        }
        self.exact.insert(a.to_string(), c.to_string());
        self.folded
            .entry(a.to_lowercase())
            .or_insert_with(|| c.to_string());
        self.canonical_to_aliases
            .entry(c.to_string())
            .or_default()
            .insert(a.to_string());
        Ok(())
    }

    pub fn resolve(&self, input: &str, prefixes: &PrefixMap) -> Option<String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(hit) = self.exact.get(trimmed) {
            return Some(prefixes.expand(hit));
        }
        let expanded = prefixes.expand(trimmed);
        if expanded != trimmed {
            if let Some(hit) = self.exact.get(&expanded) {
                return Some(prefixes.expand(hit));
            }
        }
        self.folded
            .get(&trimmed.to_lowercase())
            .map(|c| prefixes.expand(c))
    }

    pub fn aliases_for(&self, canonical: &str) -> Vec<String> {
        self.canonical_to_aliases
            .get(canonical.trim())
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.exact.len()
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }

    pub fn entries(&self) -> Vec<(String, String)> {
        self.exact
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

pub(crate) fn load_alias_index_from_graph<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<EntityAliasIndex> {
    let gn = NamedNode::new(branch_aliases_graph_iri(world, branch));
    let pred = NamedNode::new(WORLD_ENTITY_ALIAS);
    let mut index = EntityAliasIndex::new();
    for q in g.quads_in_graph(&gn, None, Some(&pred), None) {
        if let (Term::NamedNode(canon), Term::Literal(alias_lit)) = (&q.s, &q.o) {
            let _ = index.register(&alias_lit.lexical, &canon.0);
        }
    }
    Ok(index)
}

impl<D: Dataset + Send + Sync + 'static> RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    /// Load the branch-scoped deterministic `EntityAliasIndex` from `:aliases`.
    pub fn load_alias_index(&self, world: &str, branch: &str) -> SpiResult<EntityAliasIndex> {
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = load_cow_meta(&g, world, branch)?;
        load_alias_index_from_graph(&g, world, branch)
    }

    fn with_aliases_tx(
        &self,
        world: &str,
        branch: &str,
        f: impl FnOnce(&mut dyn WriteTx, &NamedNode) -> SpiResult<()>,
    ) -> SpiResult<()> {
        let _cas = self
            .cas_lock
            .lock()
            .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = load_cow_meta(&g, world, branch)?;
        let gn = NamedNode::new(branch_aliases_graph_iri(world, branch));
        let mut tx = self
            .dataset
            .begin_write()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = tx.create_graph(&gn);
        f(tx.as_mut(), &gn)?;
        tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
        Ok(())
    }

    /// Persist `(alias, canonical_iri)` pairs into `:aliases` using standard RDF 1.1 quads.
    pub fn register_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        pairs: &[(String, String)],
    ) -> SpiResult<EntityAliasIndex> {
        for (alias, canon) in pairs {
            if alias.trim().is_empty() || canon.trim().is_empty() {
                return Err(SpiError::ParseError(
                    "entity alias and canonical target must be non-empty".into(),
                ));
            }
        }
        let pred = NamedNode::new(WORLD_ENTITY_ALIAS);
        self.with_aliases_tx(world, branch, |tx, gn| {
            for (alias, canon) in pairs {
                let q = Quad {
                    s: Term::NamedNode(NamedNode::new(canon.trim())),
                    p: pred.clone(),
                    o: Term::Literal(plain_literal(alias.trim())),
                    g: Some(gn.clone()),
                };
                tx.insert(&q)
                    .map_err(|e| SpiError::Storage(e.to_string()))?;
            }
            Ok(())
        })?;
        self.load_alias_index(world, branch)
    }

    /// Resolve a surface entity reference via the branch's `EntityAliasIndex`.
    pub fn resolve_entity_alias(
        &self,
        world: &str,
        branch: &str,
        query: &str,
    ) -> SpiResult<(Option<String>, Vec<String>)> {
        let snap = self.snapshot(&world.to_string(), &branch.to_string())?;
        let idx = self.load_alias_index(world, branch)?;
        let resolved = idx.resolve(query, snap.prefixes());
        let aliases = resolved
            .as_deref()
            .map(|c| idx.aliases_for(c))
            .unwrap_or_else(|| idx.aliases_for(query));
        Ok((resolved, aliases))
    }

    pub fn register_scoped_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        entries: &[ScopedAliasEntry],
    ) -> SpiResult<usize> {
        for e in entries {
            if e.alias_text.trim().is_empty() || e.canonical_iri.trim().is_empty() {
                return Err(SpiError::ParseError(
                    "scoped alias and canonical target must be non-empty".into(),
                ));
            }
        }
        self.with_aliases_tx(world, branch, |tx, gn| {
            let nn = |iri: &str| Term::NamedNode(NamedNode::new(iri));
            let lit = |s: &str| Term::Literal(plain_literal(s));
            for e in entries {
                let sig = format!(
                    "{}|{}|{:?}|{:?}|{:?}",
                    e.canonical_iri.trim(),
                    e.alias_text.trim(),
                    e.min_reveal_cursor,
                    e.event_id.as_deref().map(str::trim),
                    e.visible_to
                );
                let subj = nn(&format!(
                    "urn:rena:world:{world}:branch:{branch}:alias:{}",
                    &sha256_hex(sig.as_bytes())[..24]
                ));
                let mut pairs = vec![
                    (RDF_TYPE, nn(WORLD_SCOPED_ALIAS_TYPE)),
                    (WORLD_ALIAS_CANONICAL, nn(e.canonical_iri.trim())),
                    (WORLD_ALIAS_TEXT, lit(e.alias_text.trim())),
                ];
                if let Some(mc) = e.min_reveal_cursor {
                    pairs.push((WORLD_ALIAS_MIN_CURSOR, lit(&mc.to_string())));
                }
                if let Some(ev) = e
                    .event_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    pairs.push((WORLD_ALIAS_EVENT_ID, lit(ev)));
                }
                for a in e
                    .visible_to
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    pairs.push((WORLD_ALIAS_VISIBLE_TO, lit(a)));
                }
                for (p, o) in pairs {
                    let q = Quad {
                        g: Some(gn.clone()),
                        s: subj.clone(),
                        p: NamedNode::new(p),
                        o,
                    };
                    tx.insert(&q)
                        .map_err(|err| SpiError::Storage(err.to_string()))?;
                }
            }
            Ok(())
        })?;
        Ok(entries.len())
    }

    pub fn read_scoped_aliases(
        &self,
        world: &str,
        branch: &str,
    ) -> SpiResult<Vec<ScopedAliasEntry>> {
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = load_cow_meta(&g, world, branch)?;
        load_scoped_aliases_from_graph(&g, world, branch)
    }
}

pub(crate) fn load_scoped_aliases_from_graph<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<Vec<ScopedAliasEntry>> {
    let gn = NamedNode::new(branch_aliases_graph_iri(world, branch));
    let rdf_type = NamedNode::new(RDF_TYPE);
    let scoped_type = Term::NamedNode(NamedNode::new(WORLD_SCOPED_ALIAS_TYPE));
    let mut out = Vec::new();
    for tq in g.quads_in_graph(&gn, None, Some(&rdf_type), Some(&scoped_type)) {
        let mut e = ScopedAliasEntry::default();
        for q in g.quads_in_graph(&gn, Some(&tq.s), None, None) {
            let v = term_identity(&q.o);
            match q.p.0.as_str() {
                WORLD_ALIAS_CANONICAL => e.canonical_iri = v,
                WORLD_ALIAS_TEXT => e.alias_text = v,
                WORLD_ALIAS_MIN_CURSOR => e.min_reveal_cursor = v.parse::<u64>().ok(),
                WORLD_ALIAS_EVENT_ID => e.event_id = Some(v),
                WORLD_ALIAS_VISIBLE_TO => {
                    e.visible_to.insert(v);
                }
                _ => {}
            }
        }
        if !e.canonical_iri.is_empty() && !e.alias_text.is_empty() {
            out.push(e);
        }
    }
    Ok(out)
}

pub fn filter_scoped_aliases(
    entries: &[ScopedAliasEntry],
    perspective: &PerspectiveSpec,
    visible_events: Option<&BTreeSet<String>>,
    prefixes: &PrefixMap,
) -> (EntityAliasIndex, BTreeSet<String>) {
    let mut idx = EntityAliasIndex::new();
    let mut hidden_tokens = BTreeSet::new();
    for e in entries {
        let in_scope = match perspective {
            PerspectiveSpec::Omniscient => true,
            PerspectiveSpec::Actor { actor } => {
                let actor_exp = prefixes.expand(actor);
                e.visible_to.is_empty()
                    || e.visible_to
                        .iter()
                        .any(|v| v == actor || prefixes.expand(v) == actor_exp)
            }
            PerspectiveSpec::Reader {
                reveal_cursor,
                revealed_events,
            } => {
                let vis_ok = e.visible_to.is_empty()
                    || e.visible_to.iter().any(|v| {
                        v.eq_ignore_ascii_case("reader") || v == "urn:rena:world-vocab:Reader"
                    });
                let cur_ok = e.min_reveal_cursor.is_none_or(|mc| *reveal_cursor >= mc);
                let ev_ok = e.event_id.as_ref().is_none_or(|ev_id| {
                    visible_events.is_some_and(|s| s.contains(ev_id))
                        && (revealed_events.is_empty() || revealed_events.contains(ev_id))
                });
                vis_ok && cur_ok && ev_ok
            }
        };
        if in_scope {
            let _ = idx.register(&e.alias_text, &e.canonical_iri);
        } else {
            hidden_tokens.insert(e.alias_text.clone());
            hidden_tokens.insert(e.canonical_iri.clone());
        }
    }
    (idx, hidden_tokens)
}

fn is_reserved_vocab_iri(iri: &str) -> bool {
    RESERVED_ALIAS_NS.iter().any(|ns| iri.starts_with(ns))
}

/// Deterministic table-lookup normalization of a non-vocabulary IRI against `:aliases`.
pub fn normalize_iri_with_aliases(
    iri: &str,
    idx: &EntityAliasIndex,
    prefixes: &PrefixMap,
) -> Option<String> {
    let trimmed = iri.trim();
    if trimmed.is_empty() || idx.is_empty() {
        return None;
    }
    let expanded = prefixes.expand(trimmed);
    if is_reserved_vocab_iri(&expanded) {
        return None;
    }
    if let Some(hit) = idx.resolve(&expanded, prefixes) {
        return Some(hit);
    }
    let compacted = prefixes.compact(&expanded);
    if compacted != expanded {
        if let Some(hit) = idx.resolve(&compacted, prefixes) {
            return Some(hit);
        }
    }
    expanded
        .rsplit_once('#')
        .or_else(|| expanded.rsplit_once('/'))
        .or_else(|| expanded.rsplit_once(':'))
        .map(|(_, local)| local)
        .filter(|local| !local.is_empty())
        .and_then(|local| idx.resolve(local, prefixes))
}

/// Normalize `Term::NamedNode` via exact `:aliases` lookup while leaving literals/bnodes untouched.
pub fn normalize_term_with_aliases(
    term: Term,
    idx: &EntityAliasIndex,
    prefixes: &PrefixMap,
) -> Term {
    match term {
        Term::NamedNode(n) => match normalize_iri_with_aliases(&n.0, idx, prefixes) {
            Some(canon) => Term::NamedNode(NamedNode::new(canon)),
            None => Term::NamedNode(n),
        },
        other => other,
    }
}

/// Normalize `holder`, `claim`, and `source` IRIs on a `CognitionAssertion` via exact `:aliases` lookup.
pub fn normalize_cognition_with_aliases(
    mut assertion: CognitionAssertion,
    idx: &EntityAliasIndex,
    prefixes: &PrefixMap,
) -> CognitionAssertion {
    let holder_exp = prefixes.expand(&assertion.holder);
    if let Some(canon) = normalize_iri_with_aliases(&holder_exp, idx, prefixes) {
        assertion.holder = canon;
    }
    let claim_exp = prefixes.expand(&assertion.claim);
    if let Some(canon) = normalize_iri_with_aliases(&claim_exp, idx, prefixes) {
        assertion.claim = canon;
    }
    if let Some(src) = assertion.source.take() {
        let src_exp = prefixes.expand(&src);
        assertion.source = Some(normalize_iri_with_aliases(&src_exp, idx, prefixes).unwrap_or(src));
    }
    assertion
}

/// Normalize parsed state `s`/`o` terms and `assertions_by_actor` in place using exact `:aliases`.
pub fn normalize_parsed_world_with_aliases(
    parsed: &mut ParsedRdfWorld,
    idx: &EntityAliasIndex,
    prefixes: &PrefixMap,
) {
    if idx.is_empty() {
        return;
    }
    for (s, _, o) in &mut parsed.state_triples {
        let orig_s = std::mem::replace(s, Term::BlankNode(String::new()));
        *s = normalize_term_with_aliases(orig_s, idx, prefixes);
        let orig_o = std::mem::replace(o, Term::BlankNode(String::new()));
        *o = normalize_term_with_aliases(orig_o, idx, prefixes);
    }
    let old_map = std::mem::take(&mut parsed.assertions_by_actor);
    let mut rebuilt: BTreeMap<String, Vec<CognitionAssertion>> = BTreeMap::new();
    for (_, list) in old_map {
        for a in list {
            let norm = normalize_cognition_with_aliases(a, idx, prefixes);
            rebuilt.entry(norm.holder.clone()).or_default().push(norm);
        }
    }
    for list in rebuilt.values_mut() {
        list.sort();
        list.dedup();
    }
    parsed.assertions_by_actor = rebuilt;
}
