//! Single-source branch mechanism anchor (`rena-mechanism-bundle/1`) & immutable content-addressed LRU cache (`DEC-004`, `DEC-005`).

use crate::codec::plain_literal;
use crate::schema_rdf::{is_mech_projection_quad, project_mechanism_quads};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    branch_schema_graph_iri, MechanismBundle, SpiError, SpiResult, WorldId, MECH_SCHEMA_VERSION,
    MECH_SCHEMA_VERSION_VALUE, WORLD_MECHANISMS_DIGEST, WORLD_MECHANISMS_JSON,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

pub const DEFAULT_SCHEMA_CACHE_CAPACITY: usize = 256;

#[derive(Debug)]
struct SchemaCacheEntry {
    last_used: AtomicU64,
    bundle: Arc<MechanismBundle>,
}

/// Content-addressed immutable mechanism cache keyed by 32-byte canonical anchor SHA-256 (`DEC-005`).
#[derive(Debug)]
pub(crate) struct SchemaLruCache {
    capacity: usize,
    clock: AtomicU64,
    entries: BTreeMap<[u8; 32], SchemaCacheEntry>,
}

impl SchemaLruCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            clock: AtomicU64::new(0),
            entries: BTreeMap::new(),
        }
    }

    pub(crate) fn get(&self, digest: &[u8; 32]) -> Option<Arc<MechanismBundle>> {
        let entry = self.entries.get(digest)?;
        let tick = self.clock.fetch_add(1, Ordering::AcqRel) + 1;
        entry.last_used.store(tick, Ordering::Release);
        Some(Arc::clone(&entry.bundle))
    }

    pub(crate) fn put(&mut self, digest: [u8; 32], bundle: Arc<MechanismBundle>) {
        let tick = self.clock.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(existing) = self.entries.get_mut(&digest) {
            existing.last_used.store(tick, Ordering::Release);
            existing.bundle = bundle;
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(k, v)| (v.last_used.load(Ordering::Acquire), *(*k)))
                .map(|(k, _)| *k)
            {
                self.entries.remove(&evict_key);
            } else {
                break;
            }
        }
        self.entries.insert(
            digest,
            SchemaCacheEntry {
                last_used: AtomicU64::new(tick),
                bundle,
            },
        );
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn contains(&self, digest: &[u8; 32]) -> bool {
        self.entries.contains_key(digest)
    }
}

pub(crate) fn digest_to_hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn parse_digest_hex(raw: &str) -> Option<[u8; 32]> {
    let s = raw.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let start = i * 2;
        *slot = u8::from_str_radix(&s[start..start + 2], 16).ok()?;
    }
    Some(out)
}

pub(crate) fn compute_schema_digest(bundle: &MechanismBundle) -> SpiResult<([u8; 32], String)> {
    let bytes = bundle.canonical_anchor_json_bytes()?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    Ok((digest, digest_to_hex(&digest)))
}

fn branch_mechanisms_subject(world: &str, branch: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:mechanisms"
    )))
}

pub(crate) fn collect_branch_schema_quads(g: &impl Graph, world: &str, branch: &str) -> Vec<Quad> {
    let bschema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    g.quads_in_graph(&bschema_gn, None, None, None).collect()
}

pub(crate) fn branch_has_schema_v2(g: &impl Graph, world: &str, branch: &str) -> bool {
    let bschema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    let subj = branch_mechanisms_subject(world, branch);
    let ver_pred = NamedNode::new(MECH_SCHEMA_VERSION);
    let ver_obj = Term::Literal(plain_literal(MECH_SCHEMA_VERSION_VALUE));
    g.quads_in_graph(&bschema_gn, Some(&subj), Some(&ver_pred), Some(&ver_obj))
        .next()
        .is_some()
}

pub(crate) fn write_branch_schema_anchor(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    bundle: &MechanismBundle,
) -> SpiResult<([u8; 32], String)> {
    let bschema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    let _ = tx.create_graph(&bschema_gn);
    let subj = branch_mechanisms_subject(world, branch);
    let bytes = bundle.canonical_anchor_json_bytes()?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let hex = digest_to_hex(&digest);
    let json_str = String::from_utf8(bytes)
        .map_err(|e| SpiError::Storage(format!("mechanism anchor utf8: {e}")))?;
    tx.insert(&Quad {
        g: Some(bschema_gn.clone()),
        s: subj,
        p: NamedNode::new(WORLD_MECHANISMS_JSON),
        o: Term::Literal(plain_literal(json_str)),
    })
    .map_err(|e| SpiError::Storage(e.to_string()))?;
    for q in project_mechanism_quads(world, branch, bundle, Some(&bschema_gn), None) {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok((digest, hex))
}

pub(crate) fn replace_branch_schema_anchor(
    existing_quads: &[Quad],
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    bundle: &MechanismBundle,
) -> SpiResult<([u8; 32], String)> {
    for q in existing_quads {
        if is_mech_projection_quad(q) {
            let _ = tx.remove(q);
        }
    }
    write_branch_schema_anchor(tx, world, branch, bundle)
}

pub(crate) fn decode_branch_schema_anchor(
    g: &impl Graph,
    world: &str,
    branch: &str,
    expected_digest: Option<[u8; 32]>,
) -> SpiResult<Option<(MechanismBundle, [u8; 32])>> {
    let bschema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    let subj = branch_mechanisms_subject(world, branch);
    let mut json_raw: Option<String> = None;
    let mut legacy_digest_raw: Option<String> = None;
    for q in g.quads_in_graph(&bschema_gn, Some(&subj), None, None) {
        if q.p.0 == WORLD_MECHANISMS_JSON {
            if json_raw.is_some() {
                return Err(SpiError::Storage(format!(
                    "duplicate mechanism anchor quads for {world}/{branch}"
                )));
            }
            if let Term::Literal(l) = q.o {
                json_raw = Some(l.lexical);
            }
        } else if q.p.0 == WORLD_MECHANISMS_DIGEST {
            if let Term::Literal(l) = q.o {
                legacy_digest_raw = Some(l.lexical);
            }
        }
    }
    let Some(raw) = json_raw else {
        if expected_digest.is_some() {
            return Err(SpiError::Storage(format!(
                "missing mechanism anchor quad for {world}/{branch}"
            )));
        }
        return Ok(None);
    };

    let bundle = MechanismBundle::from_anchor_or_raw_json(&raw)?;
    let (canonical_digest, _) = compute_schema_digest(&bundle)?;
    if let Some(expected) = expected_digest {
        let raw_digest: [u8; 32] = Sha256::digest(raw.as_bytes()).into();
        if raw_digest != expected || canonical_digest != expected {
            return Err(SpiError::Storage(format!(
                "branch schemaDigest mismatch for {world}/{branch}"
            )));
        }
    } else if let Some(legacy_hex) = legacy_digest_raw {
        let raw_bytes = bundle.canonical_json_bytes()?;
        let legacy_actual = digest_to_hex(&Sha256::digest(&raw_bytes).into());
        if legacy_actual != legacy_hex {
            return Err(SpiError::Storage(format!(
                "legacy branch mechanisms digest mismatch for {world}/{branch}"
            )));
        }
    }
    Ok(Some((bundle, canonical_digest)))
}

type WorldDefaultsMap = BTreeMap<WorldId, (Arc<MechanismBundle>, [u8; 32])>;
pub(crate) type ResolvedBranchSchema = (Option<Arc<MechanismBundle>>, Option<[u8; 32]>);

fn cache_lookup(
    schema_cache: &RwLock<SchemaLruCache>,
    digest: &[u8; 32],
) -> SpiResult<Option<Arc<MechanismBundle>>> {
    Ok(schema_cache
        .read()
        .map_err(|_| SpiError::Storage("schema cache lock poisoned".into()))?
        .get(digest))
}

fn cache_store(
    schema_cache: &RwLock<SchemaLruCache>,
    digest: [u8; 32],
    bundle: MechanismBundle,
) -> SpiResult<ResolvedBranchSchema> {
    let arc = Arc::new(bundle);
    schema_cache
        .write()
        .map_err(|_| SpiError::Storage("schema cache lock poisoned".into()))?
        .put(digest, Arc::clone(&arc));
    Ok((Some(arc), Some(digest)))
}

pub(crate) fn resolve_branch_schema_on_graph(
    g: &impl Graph,
    meta_schema_digest: Option<[u8; 32]>,
    schema_cache: &RwLock<SchemaLruCache>,
    defaults: &RwLock<WorldDefaultsMap>,
    world: &str,
    branch: &str,
) -> SpiResult<ResolvedBranchSchema> {
    if let Some(digest) = meta_schema_digest {
        if let Some(hit) = cache_lookup(schema_cache, &digest)? {
            return Ok((Some(hit), Some(digest)));
        }
        let (bundle, decoded_digest) = decode_branch_schema_anchor(g, world, branch, Some(digest))?
            .ok_or_else(|| {
                SpiError::Storage(format!(
                    "missing mechanism anchor quad for {world}/{branch}"
                ))
            })?;
        return cache_store(schema_cache, decoded_digest, bundle);
    }

    if let Some((bundle, digest)) = decode_branch_schema_anchor(g, world, branch, None)? {
        if let Some(hit) = cache_lookup(schema_cache, &digest)? {
            return Ok((Some(hit), Some(digest)));
        }
        return cache_store(schema_cache, digest, bundle);
    }

    Ok(defaults
        .read()
        .map_err(|_| SpiError::Storage("world defaults lock poisoned".into()))?
        .get(world)
        .cloned()
        .map_or((None, None), |(arc, digest)| (Some(arc), Some(digest))))
}
