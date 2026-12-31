use crate::codec::{plain_literal, term_identity};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    MechanismBundle, PrefixMap, MECH_ANCHOR_KIND, MECH_ANCHOR_SPEC, MECH_AUX_FORMULA,
    MECH_BENCHMARK_ID, MECH_BOUNDARY_KIND, MECH_BOUNDED_STOCK, MECH_BOUND_COUNT, MECH_BUNDLE,
    MECH_CONDITION, MECH_CONTRACT, MECH_DELAY_ORDER, MECH_DELAY_SPEC, MECH_DELAY_TIME_EXPR,
    MECH_DIRECTION, MECH_EMIT_EVENT, MECH_ENDPOINT, MECH_ENDPOINT_COUNT, MECH_ENDPOINT_STOCK,
    MECH_ENDPOINT_TARGET, MECH_ENTITY_TYPE, MECH_EXPRESSION, MECH_FLOW_TEMPLATE, MECH_HAS_ANCHOR,
    MECH_HAS_AUX, MECH_HAS_BOUNDARY, MECH_HAS_DELAY, MECH_HAS_FINITE_BOUNDS, MECH_HAS_FINITE_CLOCK,
    MECH_HAS_FINITE_CONDITION, MECH_HAS_FINITE_POINTS, MECH_HAS_FINITE_WEIGHT, MECH_HAS_FLOW,
    MECH_HAS_LOOKUP, MECH_HAS_OBSERVABILITY, MECH_HAS_THRESHOLD, MECH_HORIZON_DAYS, MECH_ID,
    MECH_INFLOW, MECH_INPUT_EXPR, MECH_INTEGRATION_DT, MECH_LOOKUP_TABLE, MECH_MATCH_VAR,
    MECH_MAX_BOUND, MECH_MIN_BOUND, MECH_NS, MECH_OBSERVABILITY_RULE, MECH_OBS_LEVEL,
    MECH_OBS_PREDICATE, MECH_OUTFLOW, MECH_POINT_COUNT, MECH_RATE_EXPRESSION, MECH_RATE_UNIT,
    MECH_SCHEMA_VERSION, MECH_SCHEMA_VERSION_VALUE, MECH_THRESHOLD_RULE, MECH_TIME_UNIT,
    MECH_USES_LOOKUP, RDF_TYPE, WORLD_MECHANISMS_DIGEST, WORLD_MECHANISMS_JSON, XSD_BOOLEAN,
    XSD_DOUBLE, XSD_INTEGER,
};
use std::collections::BTreeSet;

fn sanitize_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "_empty".into()
    } else {
        out
    }
}

fn iri(s: impl Into<String>) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn bool_lit(v: bool) -> Term {
    Term::Literal(Literal {
        lexical: if v { "true" } else { "false" }.into(),
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

fn dbl_lit(v: f64) -> Term {
    Term::Literal(Literal {
        lexical: format!("{v:?}"),
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    })
}

fn push_m(out: &mut Vec<Quad>, graph: Option<&NamedNode>, subj: &str, pred: &str, obj: Term) {
    out.push(Quad {
        g: graph.cloned(),
        s: Term::NamedNode(NamedNode::new(subj)),
        p: NamedNode::new(pred),
        o: obj,
    });
}

fn contains_non_finite_token(expr: &str) -> bool {
    for tok in expr.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if matches!(tok, "NaN" | "nan" | "Inf" | "inf" | "Infinity" | "infinity") {
            return true;
        }
    }
    false
}

/// Lightweight parser extracting `lookup(<table_id>, ...)` table references without coupling to ODE crate.
pub(crate) fn extract_lookup_refs(expr: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let bytes = expr.as_bytes();
    let mut i = 0;
    while i + 6 < bytes.len() {
        if expr[i..].starts_with("lookup") {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let mut j = i + 6;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if prev_ok && j < bytes.len() && bytes[j] == b'(' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let start = j;
                while j < bytes.len()
                    && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-'))
                {
                    j += 1;
                }
                if j > start {
                    let tbl = &expr[start..j];
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b',' {
                        refs.insert(tbl.to_string());
                    }
                }
            }
        }
        i += 1;
    }
    refs
}

fn lookup_node_iri(world: &str, branch: &str, tbl_id: &str) -> String {
    format!(
        "urn:rena:world:{world}:branch:{branch}:mech:lookup:{}",
        sanitize_id(tbl_id)
    )
}

pub(crate) fn is_mech_projection_quad(q: &Quad) -> bool {
    if q.p.0 == WORLD_MECHANISMS_JSON || q.p.0 == WORLD_MECHANISMS_DIGEST {
        return true;
    }
    if q.p.0.starts_with(MECH_NS) {
        return true;
    }
    if q.p.0 == RDF_TYPE && term_identity(&q.o).starts_with(MECH_NS) {
        return true;
    }
    if let Term::NamedNode(n) = &q.s {
        if n.0.starts_with("urn:rena:world:")
            && n.0.contains(":branch:")
            && n.0.contains(":action:")
        {
            return true;
        }
    }
    false
}

/// Projects `MechanismBundle` into fine-grained `mech:*` Quads for `:schema v2` (`DEC-004`).
pub(crate) fn project_mechanism_quads(
    world: &str,
    branch: &str,
    bundle: &MechanismBundle,
    graph: Option<&NamedNode>,
    _prefixes: Option<&PrefixMap>,
) -> Vec<Quad> {
    let mut out = Vec::new();
    let root = format!("urn:rena:world:{world}:branch:{branch}:mechanisms");
    let lit = |out: &mut Vec<Quad>, s: &str, p: &str, v: &str| {
        push_m(out, graph, s, p, Term::Literal(plain_literal(v)));
    };

    push_m(&mut out, graph, &root, RDF_TYPE, iri(MECH_BUNDLE));
    for (p, v) in [
        (MECH_SCHEMA_VERSION, MECH_SCHEMA_VERSION_VALUE),
        (MECH_CONTRACT, bundle.contract.as_str()),
        (MECH_BENCHMARK_ID, bundle.benchmark_id.as_str()),
        (MECH_TIME_UNIT, bundle.clock.time_unit.as_str()),
    ] {
        lit(&mut out, &root, p, v);
    }
    let clock_ok = bundle.clock.integration_dt.is_finite()
        && bundle.clock.integration_dt >= 0.0
        && bundle.clock.horizon_days.is_finite()
        && bundle.clock.horizon_days >= 0.0
        && (bundle.clock.integration_dt > 0.0
            || (bundle.flow_templates.is_empty() && bundle.delay_chains.is_empty()));
    push_m(
        &mut out,
        graph,
        &root,
        MECH_HAS_FINITE_CLOCK,
        bool_lit(clock_ok),
    );
    if bundle.clock.integration_dt.is_finite() {
        push_m(
            &mut out,
            graph,
            &root,
            MECH_INTEGRATION_DT,
            dbl_lit(bundle.clock.integration_dt),
        );
    }
    if bundle.clock.horizon_days.is_finite() {
        push_m(
            &mut out,
            graph,
            &root,
            MECH_HORIZON_DAYS,
            dbl_lit(bundle.clock.horizon_days),
        );
    }

    for (idx, tbl) in bundle.lookup_tables.iter().enumerate() {
        let node = if tbl.id.trim().is_empty() {
            format!("urn:rena:world:{world}:branch:{branch}:mech:lookup_unnamed:{idx}")
        } else {
            lookup_node_iri(world, branch, &tbl.id)
        };
        push_m(&mut out, graph, &root, MECH_HAS_LOOKUP, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_LOOKUP_TABLE));
        lit(&mut out, &node, MECH_ID, &tbl.id);
        push_m(
            &mut out,
            graph,
            &node,
            MECH_POINT_COUNT,
            int_lit(tbl.points.len() as i64),
        );
        let pts_finite = tbl
            .points
            .iter()
            .all(|(x, y)| x.is_finite() && y.is_finite());
        let strict_inc = tbl.points.windows(2).all(|w| w[1].0 > w[0].0);
        push_m(
            &mut out,
            graph,
            &node,
            MECH_HAS_FINITE_POINTS,
            bool_lit(pts_finite && strict_inc),
        );
    }

    for (idx, f) in bundle.flow_templates.iter().enumerate() {
        let node = format!(
            "urn:rena:world:{world}:branch:{branch}:mech:flow:{idx}:{}",
            sanitize_id(&f.id)
        );
        push_m(&mut out, graph, &root, MECH_HAS_FLOW, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_FLOW_TEMPLATE));
        lit(&mut out, &node, MECH_ID, &f.id);
        lit(&mut out, &node, MECH_ENTITY_TYPE, &f.match_spec.entity_type);
        if let Some(ref v) = f.match_spec.var {
            lit(&mut out, &node, MECH_MATCH_VAR, v);
        }
        lit(&mut out, &node, MECH_RATE_EXPRESSION, &f.rate_expression);
        lit(&mut out, &node, MECH_RATE_UNIT, &f.rate_unit);
        let mut ep_cnt = 0i64;
        for (ep_kind, pred, ep_opt) in [
            ("outflow", MECH_OUTFLOW, f.outflow.as_ref()),
            ("inflow", MECH_INFLOW, f.inflow.as_ref()),
        ] {
            if let Some(ep) = ep_opt {
                ep_cnt += 1;
                let ep_node = format!("{node}:{ep_kind}");
                push_m(&mut out, graph, &node, pred, iri(&ep_node));
                push_m(&mut out, graph, &ep_node, RDF_TYPE, iri(MECH_ENDPOINT));
                lit(&mut out, &ep_node, MECH_ENDPOINT_TARGET, &ep.target);
                lit(&mut out, &ep_node, MECH_ENDPOINT_STOCK, &ep.stock);
            }
        }
        push_m(&mut out, graph, &node, MECH_ENDPOINT_COUNT, int_lit(ep_cnt));
        for expr in std::iter::once(f.rate_expression.as_str()).chain(f.active_when.as_deref()) {
            for tbl_id in extract_lookup_refs(expr) {
                push_m(
                    &mut out,
                    graph,
                    &node,
                    MECH_USES_LOOKUP,
                    iri(lookup_node_iri(world, branch, &tbl_id)),
                );
            }
        }
    }

    for (idx, a) in bundle.aux_formulas.iter().enumerate() {
        let node = format!(
            "urn:rena:world:{world}:branch:{branch}:mech:aux:{idx}:{}",
            sanitize_id(&a.id)
        );
        push_m(&mut out, graph, &root, MECH_HAS_AUX, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_AUX_FORMULA));
        push_m(
            &mut out,
            graph,
            &node,
            MECH_ID,
            Term::Literal(plain_literal(&a.id)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_EXPRESSION,
            Term::Literal(plain_literal(&a.expression)),
        );
        for tbl_id in extract_lookup_refs(&a.expression) {
            push_m(
                &mut out,
                graph,
                &node,
                MECH_USES_LOOKUP,
                iri(lookup_node_iri(world, branch, &tbl_id)),
            );
        }
    }

    for (idx, d) in bundle.delay_chains.iter().enumerate() {
        let node = format!(
            "urn:rena:world:{world}:branch:{branch}:mech:delay:{idx}:{}",
            sanitize_id(&d.id)
        );
        push_m(&mut out, graph, &root, MECH_HAS_DELAY, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_DELAY_SPEC));
        push_m(
            &mut out,
            graph,
            &node,
            MECH_ID,
            Term::Literal(plain_literal(&d.id)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_DELAY_ORDER,
            int_lit(i64::from(d.order)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_INPUT_EXPR,
            Term::Literal(plain_literal(&d.input_expression)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_DELAY_TIME_EXPR,
            Term::Literal(plain_literal(&d.delay_time_expression)),
        );
        for e in [&d.input_expression, &d.delay_time_expression] {
            for tbl_id in extract_lookup_refs(e) {
                push_m(
                    &mut out,
                    graph,
                    &node,
                    MECH_USES_LOOKUP,
                    iri(lookup_node_iri(world, branch, &tbl_id)),
                );
            }
        }
    }

    for (idx, r) in bundle.threshold_rules.iter().enumerate() {
        let node = format!(
            "urn:rena:world:{world}:branch:{branch}:mech:threshold:{idx}:{}",
            sanitize_id(&r.id)
        );
        push_m(&mut out, graph, &root, MECH_HAS_THRESHOLD, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_THRESHOLD_RULE));
        push_m(
            &mut out,
            graph,
            &node,
            MECH_ID,
            Term::Literal(plain_literal(&r.id)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_ENTITY_TYPE,
            Term::Literal(plain_literal(&r.match_type)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_CONDITION,
            Term::Literal(plain_literal(&r.condition)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_DIRECTION,
            Term::Literal(plain_literal(format!("{:?}", r.direction))),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_EMIT_EVENT,
            Term::Literal(plain_literal(&r.emit_event)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_HAS_FINITE_CONDITION,
            bool_lit(!contains_non_finite_token(&r.condition)),
        );
        for tbl_id in extract_lookup_refs(&r.condition) {
            push_m(
                &mut out,
                graph,
                &node,
                MECH_USES_LOOKUP,
                iri(lookup_node_iri(world, branch, &tbl_id)),
            );
        }
    }

    for (idx, b) in bundle.stock_boundaries.iter().enumerate() {
        let node = format!("urn:rena:world:{world}:branch:{branch}:mech:boundary:{idx}");
        push_m(&mut out, graph, &root, MECH_HAS_BOUNDARY, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_BOUNDED_STOCK));
        let kind_s = format!("{:?}", b.kind);
        lit(&mut out, &node, MECH_ENTITY_TYPE, &b.entity_type);
        lit(&mut out, &node, MECH_ENDPOINT_STOCK, &b.stock);
        lit(&mut out, &node, MECH_BOUNDARY_KIND, &kind_s);
        let bcnt = i64::from(b.min.is_some()) + i64::from(b.max.is_some());
        let order_ok = match (b.min, b.max) {
            (Some(lo), Some(hi)) => lo <= hi,
            _ => true,
        };
        let bounds_finite =
            b.min.is_none_or(f64::is_finite) && b.max.is_none_or(f64::is_finite) && order_ok;
        push_m(&mut out, graph, &node, MECH_BOUND_COUNT, int_lit(bcnt));
        push_m(
            &mut out,
            graph,
            &node,
            MECH_HAS_FINITE_BOUNDS,
            bool_lit(bounds_finite),
        );
        if let Some(lo) = b.min.filter(|v| v.is_finite()) {
            push_m(&mut out, graph, &node, MECH_MIN_BOUND, dbl_lit(lo));
        }
        if let Some(hi) = b.max.filter(|v| v.is_finite()) {
            push_m(&mut out, graph, &node, MECH_MAX_BOUND, dbl_lit(hi));
        }
    }

    out.extend(crate::action_bridge::project_action_schemas_best_effort(
        world,
        branch,
        &bundle.action_schemas,
        graph,
        &root,
    ));

    for (idx, obs) in bundle.observability.iter().enumerate() {
        let node = format!("urn:rena:world:{world}:branch:{branch}:mech:obs:{idx}");
        push_m(&mut out, graph, &root, MECH_HAS_OBSERVABILITY, iri(&node));
        push_m(
            &mut out,
            graph,
            &node,
            RDF_TYPE,
            iri(MECH_OBSERVABILITY_RULE),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_OBS_PREDICATE,
            Term::Literal(plain_literal(&obs.predicate)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_OBS_LEVEL,
            Term::Literal(plain_literal(format!("{:?}", obs.level))),
        );
    }

    for (idx, anc) in bundle.anchors.iter().enumerate() {
        let node = format!(
            "urn:rena:world:{world}:branch:{branch}:mech:anchor:{idx}:{}",
            sanitize_id(&anc.id)
        );
        push_m(&mut out, graph, &root, MECH_HAS_ANCHOR, iri(&node));
        push_m(&mut out, graph, &node, RDF_TYPE, iri(MECH_ANCHOR_SPEC));
        push_m(
            &mut out,
            graph,
            &node,
            MECH_ID,
            Term::Literal(plain_literal(&anc.id)),
        );
        push_m(
            &mut out,
            graph,
            &node,
            MECH_ANCHOR_KIND,
            Term::Literal(plain_literal(anc.kind.as_str())),
        );
        let w_ok = anc.weight.is_none_or(|w| w.is_finite() && w >= 0.0);
        push_m(
            &mut out,
            graph,
            &node,
            MECH_HAS_FINITE_WEIGHT,
            bool_lit(w_ok),
        );
    }

    out
}
