//! Pure RDF 1.1 Reification persistence for dynamic `:gates` (`WP-P2-2a` / `#124`).

use crate::codec::plain_literal;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    branch_gates_graph_iri, canonical_term_key, SpiError, SpiResult, WriteGate, WriteGateKey,
    WriteGateMode, WORLD_GATE_MODE, WORLD_GATE_OBSERVER,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const RDF_SUBJ: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#subject";
const RDF_PRED: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate";
const RDF_OBJ: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#object";

fn gate_subject(w: &str, s: &Term, p: &NamedNode, o: &Term) -> SpiResult<Term> {
    let (sk, ok) = (canonical_term_key(s)?, canonical_term_key(o)?);
    let mut h = Sha256::new();
    for part in [sk.as_bytes(), &[0u8], p.0.as_bytes(), &[0u8], ok.as_bytes()] {
        h.update(part);
    }
    Ok(Term::NamedNode(NamedNode::new(format!(
        "urn:rena:world:{w}:gate:{:x}",
        h.finalize()
    ))))
}

fn gate_triples(w: &str, g: &WriteGate) -> SpiResult<BTreeSet<WriteGateKey>> {
    let s = gate_subject(w, &g.subject, &g.predicate, &g.object)?;
    let mut out = BTreeSet::from([
        (s.clone(), NamedNode::new(RDF_SUBJ), g.subject.clone()),
        (
            s.clone(),
            NamedNode::new(RDF_PRED),
            Term::NamedNode(g.predicate.clone()),
        ),
        (s.clone(), NamedNode::new(RDF_OBJ), g.object.clone()),
        (
            s.clone(),
            NamedNode::new(WORLD_GATE_MODE),
            Term::Literal(plain_literal(g.mode.code())),
        ),
    ]);
    for obs in &g.observers {
        out.insert((
            s.clone(),
            NamedNode::new(WORLD_GATE_OBSERVER),
            Term::NamedNode(NamedNode::new(obs)),
        ));
    }
    Ok(out)
}

/// Decodes all dynamic write-provenance gates from `:gates`.
pub(crate) fn read_branch_gates<G: Graph>(
    g: &G,
    w: &str,
    b: &str,
) -> SpiResult<BTreeMap<WriteGateKey, WriteGate>> {
    let gn = NamedNode::new(branch_gates_graph_iri(w, b));
    let mut grouped: BTreeMap<Term, Vec<(NamedNode, Term)>> = BTreeMap::new();
    for q in g.quads_in_graph(&gn, None, None, None) {
        grouped.entry(q.s).or_default().push((q.p, q.o));
    }
    let mut out = BTreeMap::new();
    for (gate_subj, props) in grouped {
        let (mut so, mut po, mut oo, mut mo) = (None, None, None, None);
        let mut observers = BTreeSet::new();
        for (p, o) in props {
            match (p.0.as_str(), o) {
                (RDF_SUBJ, o) => so = Some(o),
                (RDF_PRED, Term::NamedNode(pred)) => po = Some(pred),
                (RDF_OBJ, o) => oo = Some(o),
                (WORLD_GATE_MODE, Term::Literal(lit)) => {
                    mo = Some(WriteGateMode::from_code(&lit.lexical)?)
                }
                (WORLD_GATE_OBSERVER, Term::NamedNode(n)) => {
                    observers.insert(n.0);
                }
                (WORLD_GATE_OBSERVER, Term::Literal(l)) => {
                    observers.insert(l.lexical);
                }
                _ => {}
            }
        }
        let (Some(s), Some(p), Some(o), Some(mode)) = (so, po, oo, mo) else {
            return Err(SpiError::Storage(format!(
                "corrupt gate {gate_subj:?} in {w}/{b}"
            )));
        };
        let key = (s.clone(), p.clone(), o.clone());
        out.insert(
            key,
            WriteGate {
                subject: s,
                predicate: p,
                object: o,
                mode,
                observers,
            },
        );
    }
    Ok(out)
}

/// Applies exact `:gates` quad diff inside `RecordingTx` (preserves incremental `2a` rollback).
pub(crate) fn write_branch_gates_diff_in_tx<T: WriteTx + ?Sized>(
    tx: &mut T,
    w: &str,
    b: &str,
    before: &BTreeMap<WriteGateKey, WriteGate>,
    after: &BTreeMap<WriteGateKey, WriteGate>,
) -> SpiResult<()> {
    let gn = NamedNode::new(branch_gates_graph_iri(w, b));
    let changed: Vec<&WriteGateKey> = before
        .keys()
        .chain(after.keys())
        .filter(|k| before.get(*k) != after.get(*k))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    if !after.is_empty() {
        let _ = tx.create_graph(&gn);
    }
    let to_quad = |(s, p, o): &(Term, NamedNode, Term)| Quad {
        g: Some(gn.clone()),
        s: s.clone(),
        p: p.clone(),
        o: o.clone(),
    };
    for key in changed {
        let decode_opt = |map: &BTreeMap<WriteGateKey, WriteGate>| {
            Ok::<_, SpiError>(
                map.get(key)
                    .map(|g| gate_triples(w, g))
                    .transpose()?
                    .unwrap_or_default(),
            )
        };
        let (old_set, new_set) = (decode_opt(before)?, decode_opt(after)?);
        for t in old_set.difference(&new_set) {
            tx.remove(&to_quad(t))
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
        for t in new_set.difference(&old_set) {
            tx.insert(&to_quad(t))
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
    }
    Ok(())
}
