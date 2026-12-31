//! Discrete & threshold Event Calculus (`ec:*`) emission excluding continuous stocks (`WP-P1-1`).

use crate::codec::{plain_literal, term_identity};
use rena_owl::ec::vocab::{
    EC_EVENT, EC_FLUENT_OF, EC_HAPPENS_AT, EC_INITIALLY, EC_INITIATES, EC_PROP, EC_TERMINATES,
    EC_VALUE, XSD_BOOLEAN, XSD_DECIMAL,
};
use rena_owl::ec::EventCalculus;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Graph, WriteTx};
use rena_world_spi::{
    branch_ec_graph_iri, branch_schema_inferred_graph_iri, CommittedEvent, MechanismBundle,
    SpiError, SpiResult, COG_NS, PROV_NS, RDF_TYPE, SYS_URN_PREFIX, WORLD_EVENT_KIND, WORLD_NS,
    XSD_DOUBLE,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

fn collect_declared_stock_predicates(bundle: Option<&MechanismBundle>) -> BTreeSet<String> {
    let mut preds = BTreeSet::new();
    let Some(b) = bundle else {
        return preds;
    };
    for f in &b.flow_templates {
        if let Some(ep) = &f.outflow {
            preds.insert(local_seg(&ep.stock).to_string());
        }
        if let Some(ep) = &f.inflow {
            preds.insert(local_seg(&ep.stock).to_string());
        }
    }
    for sb in &b.stock_boundaries {
        preds.insert(local_seg(&sb.stock).to_string());
    }
    preds
}

fn local_seg(raw: &str) -> &str {
    match raw.rfind([':', '#', '/']) {
        Some(idx) => &raw[idx + 1..],
        None => raw,
    }
}

fn is_numeric_literal(t: &Term) -> bool {
    let Term::Literal(lit) = t else {
        return false;
    };
    let Some(dt) = &lit.datatype else {
        return false;
    };
    dt.0 == XSD_DOUBLE
        || dt.0 == "http://www.w3.org/2001/XMLSchema#float"
        || dt.0 == XSD_DECIMAL
        || dt.0 == "http://www.w3.org/2001/XMLSchema#integer"
}

/// Returns `true` when triple `(s, p, o)` is a continuous Stock, internal sys quad, or meta quad.
pub(crate) fn is_continuous_stock_or_internal_triple(
    s: &Term,
    p: &NamedNode,
    o: &Term,
    declared_stock_locals: &BTreeSet<String>,
) -> bool {
    if let Term::NamedNode(sn) = s {
        if sn.0.starts_with(SYS_URN_PREFIX) {
            return true;
        }
    }
    if let Term::NamedNode(on) = o {
        if on.0.starts_with(SYS_URN_PREFIX) {
            return true;
        }
    }
    if p.0.starts_with(SYS_URN_PREFIX)
        || p.0.starts_with(WORLD_NS)
        || p.0.starts_with(COG_NS)
        || p.0.starts_with(PROV_NS)
    {
        return true;
    }
    if let Term::Literal(lit) = o {
        if let Some(ref dt) = lit.datatype {
            if dt.0 == XSD_DOUBLE || dt.0 == "http://www.w3.org/2001/XMLSchema#float" {
                return true;
            }
        }
    }
    declared_stock_locals.contains(local_seg(&p.0)) && is_numeric_literal(o)
}

fn fluent_iri(world: &str, branch: &str, s: &Term, p: &NamedNode, o: &Term) -> NamedNode {
    let mut h = Sha256::new();
    h.update(world.as_bytes());
    h.update([0]);
    h.update(branch.as_bytes());
    h.update([0]);
    h.update(term_identity(s).as_bytes());
    h.update([0]);
    h.update(p.0.as_bytes());
    h.update([0]);
    h.update(term_identity(o).as_bytes());
    let digest: [u8; 32] = h.finalize().into();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        hex.push_str(&format!("{b:02x}"));
    }
    NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:ec:fluent:{hex}"
    ))
}

fn ec_quad(ec_gn: &NamedNode, s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: Some(ec_gn.clone()),
        s,
        p: NamedNode::new(p),
        o,
    }
}

fn emit_fluent_decl(
    tx: &mut dyn WriteTx,
    ec_gn: &NamedNode,
    world: &str,
    branch: &str,
    s: &Term,
    p: &NamedNode,
    o: &Term,
) -> SpiResult<Term> {
    let fnode = Term::NamedNode(fluent_iri(world, branch, s, p, o));
    for q in [
        ec_quad(ec_gn, fnode.clone(), EC_FLUENT_OF, s.clone()),
        ec_quad(ec_gn, fnode.clone(), EC_PROP, Term::NamedNode(p.clone())),
        ec_quad(ec_gn, fnode.clone(), EC_VALUE, o.clone()),
    ] {
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(fnode)
}

fn decimal_time_literal(t: f64) -> SpiResult<Term> {
    if !t.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "ec:happensAt time must be finite, got {t}"
        )));
    }
    let clean = if t == 0.0 { 0.0 } else { t };
    Ok(Term::Literal(Literal {
        lexical: format!("{clean}"),
        datatype: Some(NamedNode::new(XSD_DECIMAL)),
        lang: None,
        dir: None,
    }))
}

fn bool_true_literal() -> Term {
    Term::Literal(Literal {
        lexical: "true".into(),
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

/// Emits `ec:initially` fluent intervals into `:ec` for non-continuous initial state triples.
pub(crate) fn emit_ec_init(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    initial_triples: &BTreeSet<(Term, NamedNode, Term)>,
    mechanisms: Option<&MechanismBundle>,
) -> SpiResult<()> {
    let stock_locals = collect_declared_stock_predicates(mechanisms);
    let discrete: Vec<_> = initial_triples
        .iter()
        .filter(|(s, p, o)| {
            *p != NamedNode::new(RDF_TYPE)
                && !is_continuous_stock_or_internal_triple(s, p, o, &stock_locals)
        })
        .collect();
    if discrete.is_empty() {
        return Ok(());
    }
    let ec_gn = NamedNode::new(branch_ec_graph_iri(world, branch));
    let _ = tx.create_graph(&ec_gn);
    for (s, p, o) in discrete {
        let fnode = emit_fluent_decl(tx, &ec_gn, world, branch, s, p, o)?;
        tx.insert(&ec_quad(&ec_gn, fnode, EC_INITIALLY, bool_true_literal()))
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

/// Emits `ec:Event` (`ec:happensAt` xsd:decimal) for discrete changes and threshold/action events.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_ec_commit(
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    head: &str,
    commit_time: f64,
    quad_deletes: &[Quad],
    quad_inserts: &[Quad],
    events: &[CommittedEvent],
    mechanisms: Option<&MechanismBundle>,
) -> SpiResult<()> {
    let stock_locals = collect_declared_stock_predicates(mechanisms);
    let del_set: BTreeSet<(Term, NamedNode, Term)> = quad_deletes
        .iter()
        .filter(|q| {
            q.p.0 != RDF_TYPE
                && !is_continuous_stock_or_internal_triple(&q.s, &q.p, &q.o, &stock_locals)
        })
        .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
        .collect();
    let ins_set: BTreeSet<(Term, NamedNode, Term)> = quad_inserts
        .iter()
        .filter(|q| {
            q.p.0 != RDF_TYPE
                && !is_continuous_stock_or_internal_triple(&q.s, &q.p, &q.o, &stock_locals)
        })
        .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
        .collect();

    let net_deletes: Vec<_> = del_set.difference(&ins_set).collect();
    let net_inserts: Vec<_> = ins_set.difference(&del_set).collect();

    if net_deletes.is_empty() && net_inserts.is_empty() && events.is_empty() {
        return Ok(());
    }

    let ec_gn = NamedNode::new(branch_ec_graph_iri(world, branch));
    let _ = tx.create_graph(&ec_gn);

    if !net_deletes.is_empty() || !net_inserts.is_empty() {
        let ev_node = Term::NamedNode(NamedNode::new(format!(
            "urn:rena:world:{world}:branch:{branch}:ec:ev:commit:{head}"
        )));
        tx.insert(&ec_quad(
            &ec_gn,
            ev_node.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(EC_EVENT)),
        ))
        .map_err(|e| SpiError::Storage(e.to_string()))?;
        tx.insert(&ec_quad(
            &ec_gn,
            ev_node.clone(),
            EC_HAPPENS_AT,
            decimal_time_literal(commit_time)?,
        ))
        .map_err(|e| SpiError::Storage(e.to_string()))?;
        for (s, p, o) in net_deletes {
            let fnode = emit_fluent_decl(tx, &ec_gn, world, branch, s, p, o)?;
            tx.insert(&ec_quad(&ec_gn, ev_node.clone(), EC_TERMINATES, fnode))
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
        for (s, p, o) in net_inserts {
            let fnode = emit_fluent_decl(tx, &ec_gn, world, branch, s, p, o)?;
            tx.insert(&ec_quad(&ec_gn, ev_node.clone(), EC_INITIATES, fnode))
                .map_err(|e| SpiError::Storage(e.to_string()))?;
        }
    }

    for (idx, ev) in events.iter().enumerate() {
        let ev_node = Term::NamedNode(NamedNode::new(format!(
            "urn:rena:world:{world}:branch:{branch}:ec:ev:dom:{head}:{idx}"
        )));
        let target_term = if ev.target_entity.trim().is_empty() {
            Term::NamedNode(NamedNode::new(format!(
                "urn:rena:world:{world}:entity:self"
            )))
        } else {
            Term::NamedNode(NamedNode::new(&ev.target_entity))
        };
        let prop_nn = NamedNode::new(WORLD_EVENT_KIND);
        let val_term = Term::Literal(plain_literal(&ev.kind));
        tx.insert(&ec_quad(
            &ec_gn,
            ev_node.clone(),
            RDF_TYPE,
            Term::NamedNode(NamedNode::new(EC_EVENT)),
        ))
        .map_err(|e| SpiError::Storage(e.to_string()))?;
        tx.insert(&ec_quad(
            &ec_gn,
            ev_node.clone(),
            EC_HAPPENS_AT,
            decimal_time_literal(ev.time)?,
        ))
        .map_err(|e| SpiError::Storage(e.to_string()))?;
        let fnode = emit_fluent_decl(tx, &ec_gn, world, branch, &target_term, &prop_nn, &val_term)?;
        tx.insert(&ec_quad(&ec_gn, ev_node, EC_INITIATES, fnode))
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }

    Ok(())
}

pub(crate) fn copy_named_graph_on_fork<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    old_graph_iri: &str,
    new_graph_iri: &str,
) -> SpiResult<()> {
    let old_gn = NamedNode::new(old_graph_iri);
    let new_gn = NamedNode::new(new_graph_iri);
    let quads: Vec<Quad> = g.quads_in_graph(&old_gn, None, None, None).collect();
    if quads.is_empty() {
        return Ok(());
    }
    let _ = tx.create_graph(&new_gn);
    for mut q in quads {
        q.g = Some(new_gn.clone());
        tx.insert(&q)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn replace_schema_inferred_graph<G: Graph>(
    g: &G,
    tx: &mut dyn WriteTx,
    world: &str,
    branch: &str,
    quads: &[Quad],
) -> SpiResult<()> {
    let inf_gn = NamedNode::new(branch_schema_inferred_graph_iri(world, branch));
    for existing in g.quads_in_graph(&inf_gn, None, None, None) {
        let _ = tx.remove(&existing);
    }
    if quads.is_empty() {
        let _ = tx.drop_graph(&inf_gn);
        return Ok(());
    }
    let _ = tx.create_graph(&inf_gn);
    for q in quads {
        let mut stored = q.clone();
        stored.g = Some(inf_gn.clone());
        tx.insert(&stored)
            .map_err(|e| SpiError::Storage(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn build_branch_event_calculus<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
) -> SpiResult<EventCalculus> {
    let ec_gn = NamedNode::new(branch_ec_graph_iri(world, branch));
    let quads: Vec<Quad> = g.quads_in_graph(&ec_gn, None, None, None).collect();
    EventCalculus::from_quads(&quads).map_err(|e| SpiError::Storage(format!("ec build: {e}")))
}
