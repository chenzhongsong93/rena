use crate::st_derive::{
    delay_iri, derive_st_graph, DerivedLoopKind, RDF_OBJECT, RDF_PREDICATE, RDF_SUBJECT,
    ST_BALANCING_LOOP, ST_CONFIDENCE, ST_CYCLE_LENGTH, ST_DELAY_MAGNITUDE, ST_DOMINANT_DELAY_MAG,
    ST_ENDPOINT_ROLE, ST_FROM, ST_HAS_DELAY, ST_HAS_EDGE, ST_HAS_MEMBER, ST_INFLUENCE_EDGE,
    ST_MIXED_LOOP, ST_NEGATIVELY_INFLUENCES, ST_NON_MONOTONIC_INFLUENCE, ST_POLARITY,
    ST_POSITIVELY_INFLUENCES, ST_REINFORCING_LOOP, ST_REVEALED_AT, ST_SOURCE_MECHANISM,
    ST_TARGET_ROLE, ST_TO,
};
use crate::st_leverage::derive_leverage_quads;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    MechanismBundle, Polarity, PrefixMap, SpiResult, RDF_TYPE, XSD_BOOLEAN, XSD_DECIMAL,
    XSD_INTEGER,
};
use std::collections::{BTreeMap, BTreeSet};

fn iri_term(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn st_quad(s: &str, p: &str, o: Term) -> Quad {
    Quad::triple(iri_term(s), NamedNode::new(p), o)
}

fn lit_term(val: impl Into<String>, dt: Option<&str>) -> Term {
    Term::Literal(Literal {
        lexical: val.into(),
        datatype: dt.map(NamedNode::new),
        lang: None,
        dir: None,
    })
}

fn bool_lit(v: bool) -> Term {
    lit_term(if v { "true" } else { "false" }, Some(XSD_BOOLEAN))
}

/// Materializes `st:*` edges, standard W3C RDF reification annotations, and bounded Tarjan loops as RDF Quads.
pub fn derive_st_quads(bundle: &MechanismBundle, prefixes: &PrefixMap) -> SpiResult<Vec<Quad>> {
    let summary = derive_st_graph(bundle, prefixes)?;
    let mut pair_polarities: BTreeMap<(String, String), (bool, bool)> = BTreeMap::new();
    for e in &summary.edges {
        let entry = pair_polarities
            .entry((e.from.clone(), e.to.clone()))
            .or_insert((false, false));
        match e.polarity {
            Polarity::Pos => entry.0 = true,
            Polarity::Neg => entry.1 = true,
        }
    }
    let mut emitted_non_mono: BTreeSet<(String, String)> = BTreeSet::new();
    let mut quads = Vec::new();
    for e in &summary.edges {
        let pred = match e.polarity {
            Polarity::Pos => ST_POSITIVELY_INFLUENCES,
            Polarity::Neg => ST_NEGATIVELY_INFLUENCES,
        };
        let (src, dst) = (iri_term(&e.from), iri_term(&e.to));
        quads.push(st_quad(&e.from, pred, dst.clone()));
        let mixed_across_endpoints = pair_polarities
            .get(&(e.from.clone(), e.to.clone()))
            .is_some_and(|&(p, n)| p && n);
        if (e.non_monotonic || mixed_across_endpoints)
            && emitted_non_mono.insert((e.from.clone(), e.to.clone()))
        {
            quads.push(st_quad(&e.from, ST_NON_MONOTONIC_INFLUENCE, dst.clone()));
        }
        quads.push(st_quad(&e.edge_iri, RDF_TYPE, iri_term(ST_INFLUENCE_EDGE)));
        quads.push(st_quad(&e.edge_iri, RDF_SUBJECT, src.clone()));
        quads.push(st_quad(&e.edge_iri, RDF_PREDICATE, iri_term(pred)));
        quads.push(st_quad(&e.edge_iri, RDF_OBJECT, dst.clone()));
        quads.push(st_quad(&e.edge_iri, ST_FROM, src));
        quads.push(st_quad(&e.edge_iri, ST_TO, dst));
        quads.push(st_quad(
            &e.edge_iri,
            ST_POLARITY,
            lit_term(
                if e.polarity == Polarity::Pos {
                    "pos"
                } else {
                    "neg"
                },
                None,
            ),
        ));
        if let Some(role) = &e.endpoint_role {
            quads.push(st_quad(&e.edge_iri, ST_ENDPOINT_ROLE, lit_term(role, None)));
        }
        if let Some(target_role) = &e.target_role {
            quads.push(st_quad(
                &e.edge_iri,
                ST_TARGET_ROLE,
                lit_term(target_role, None),
            ));
        }
        quads.push(st_quad(&e.edge_iri, ST_HAS_DELAY, bool_lit(e.has_delay)));
        if let Some(d) = e.delay_magnitude {
            quads.push(st_quad(
                &e.edge_iri,
                ST_DELAY_MAGNITUDE,
                iri_term(delay_iri(d)),
            ));
        }
        if let Some(c) = e.confidence {
            quads.push(st_quad(
                &e.edge_iri,
                ST_CONFIDENCE,
                lit_term(format!("{c}"), Some(XSD_DECIMAL)),
            ));
        }
        if let Some(rev) = &e.revealed_at {
            quads.push(st_quad(&e.edge_iri, ST_REVEALED_AT, lit_term(rev, None)));
        }
        quads.push(st_quad(
            &e.edge_iri,
            ST_SOURCE_MECHANISM,
            lit_term(&e.source_mechanism, None),
        ));
    }
    for lp in &summary.loops {
        let kind_iri = match lp.kind {
            DerivedLoopKind::Reinforcing => ST_REINFORCING_LOOP,
            DerivedLoopKind::Balancing => ST_BALANCING_LOOP,
            DerivedLoopKind::Mixed => ST_MIXED_LOOP,
        };
        quads.push(st_quad(&lp.loop_iri, RDF_TYPE, iri_term(kind_iri)));
        quads.push(st_quad(
            &lp.loop_iri,
            ST_CYCLE_LENGTH,
            lit_term(lp.members.len().to_string(), Some(XSD_INTEGER)),
        ));
        quads.push(st_quad(&lp.loop_iri, ST_HAS_DELAY, bool_lit(lp.has_delay)));
        if let Some(d) = lp.dominant_delay {
            quads.push(st_quad(
                &lp.loop_iri,
                ST_DOMINANT_DELAY_MAG,
                iri_term(delay_iri(d)),
            ));
        }
        for m in &lp.members {
            quads.push(st_quad(&lp.loop_iri, ST_HAS_MEMBER, iri_term(m)));
        }
        for ei in &lp.edge_iris {
            quads.push(st_quad(&lp.loop_iri, ST_HAS_EDGE, iri_term(ei)));
        }
    }
    quads.extend(derive_leverage_quads(bundle, &summary, prefixes));
    Ok(quads)
}
