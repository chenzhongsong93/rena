use crate::goals::{local_name, lookup_scalar, resolve_value_ref};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    CognitionAssertion, EpistemicKind, GraphEffect, PrefixMap, Truth4, WorldDelta, WorldView,
    XSD_DOUBLE,
};
use std::collections::BTreeSet;

pub(crate) fn apply_graph_effect_to_delta(
    view: &dyn WorldView,
    prefixes: &PrefixMap,
    quads: &[Quad],
    target_entity: &str,
    eff: &GraphEffect,
    delta: &mut WorldDelta,
) {
    match eff {
        GraphEffect::SetProperty {
            target,
            predicate,
            value,
        } => {
            let ent_iri = resolve_th_target(prefixes, target_entity, target);
            let pred_iri = resolve_pred(prefixes, quads, &ent_iri, predicate);
            let val_iri = resolve_value_ref(prefixes, &ent_iri, value);
            replace_delta_quad(
                view,
                delta,
                &ent_iri,
                &pred_iri,
                Term::NamedNode(NamedNode::new(val_iri)),
            );
        }
        GraphEffect::SetScalar {
            target,
            stock,
            value,
        } => {
            if value.is_finite() {
                let ent_iri = resolve_th_target(prefixes, target_entity, target);
                let pred_iri = resolve_pred(prefixes, quads, &ent_iri, stock);
                replace_delta_quad(
                    view,
                    delta,
                    &ent_iri,
                    &pred_iri,
                    Term::Literal(double_literal(*value)),
                );
            }
        }
        GraphEffect::JumpStock {
            target,
            stock,
            delta: fixed_delta,
            delta_factor,
            ..
        } => {
            let ent_iri = resolve_th_target(prefixes, target_entity, target);
            let pred_iri = resolve_pred(prefixes, quads, &ent_iri, stock);
            let base_val = lookup_delta_or_quad_scalar(prefixes, quads, delta, &ent_iri, &pred_iri);
            if let Some(cur) = base_val {
                let change = fixed_delta
                    .or_else(|| delta_factor.map(|f| cur * f))
                    .unwrap_or(0.0);
                let next = cur + change;
                if next.is_finite() {
                    replace_delta_quad(
                        view,
                        delta,
                        &ent_iri,
                        &pred_iri,
                        Term::Literal(double_literal(next)),
                    );
                }
            }
        }
        GraphEffect::RecordReport {
            holder,
            claim,
            truth,
            source,
        } => {
            if let Ok(t_val) = Truth4::from_code(truth) {
                let holder_iri = resolve_th_target(prefixes, target_entity, holder);
                let claim_iri = resolve_value_ref(prefixes, &holder_iri, claim);
                let source_iri = resolve_th_target(prefixes, target_entity, source);
                let t = delta.new_time.unwrap_or_else(|| view.current_time());
                delta.cognition_adds.push(CognitionAssertion {
                    id: format!(
                        "urn:rena:cognition:th:{}:{}:{}",
                        t.to_bits(),
                        local_name(&holder_iri),
                        local_name(&claim_iri)
                    ),
                    holder: holder_iri,
                    kind: EpistemicKind::Report,
                    claim: claim_iri,
                    truth: t_val,
                    source: Some(source_iri),
                    timestamp_key: Some(format!("{t:.4}")),
                });
            }
        }
        GraphEffect::SetRoutesFromStatus { from, value } => {
            let from_iri = resolve_th_target(prefixes, target_entity, from);
            let new_status = resolve_value_ref(prefixes, &from_iri, value);
            let mut routes = BTreeSet::new();
            for q in quads {
                if local_name(&q.p.0) == "from" && term_iri(&q.o).as_deref() == Some(&from_iri) {
                    if let Term::NamedNode(s) = &q.s {
                        routes.insert(s.0.clone());
                    }
                }
            }
            for r in routes {
                let pred = resolve_pred(prefixes, quads, &r, "status");
                replace_delta_quad(
                    view,
                    delta,
                    &r,
                    &pred,
                    Term::NamedNode(NamedNode::new(new_status.clone())),
                );
            }
        }
    }
}

pub(crate) fn replace_delta_quad(
    view: &dyn WorldView,
    delta: &mut WorldDelta,
    ent_iri: &str,
    pred_iri: &str,
    new_obj: Term,
) {
    let want_local = local_name(pred_iri);
    delta.quad_inserts.retain(|q| {
        !(term_iri(&q.s).as_deref() == Some(ent_iri)
            && (q.p.0 == pred_iri || local_name(&q.p.0) == want_local))
    });
    let subj = Term::NamedNode(NamedNode::new(ent_iri));
    for old_o in view.object_values(ent_iri, pred_iri) {
        let rm = Quad::triple(subj.clone(), NamedNode::new(pred_iri), old_o);
        if !delta.quad_deletes.contains(&rm) {
            delta.quad_deletes.push(rm);
        }
    }
    delta
        .quad_inserts
        .push(Quad::triple(subj, NamedNode::new(pred_iri), new_obj));
}

fn lookup_delta_or_quad_scalar(
    prefixes: &PrefixMap,
    quads: &[Quad],
    delta: &WorldDelta,
    ent_iri: &str,
    pred_iri: &str,
) -> Option<f64> {
    let want_local = local_name(pred_iri);
    for q in delta.quad_inserts.iter().rev() {
        if term_iri(&q.s).as_deref() == Some(ent_iri)
            && (q.p.0 == pred_iri || local_name(&q.p.0) == want_local)
        {
            if let Term::Literal(l) = &q.o {
                if let Ok(v) = l.lexical.parse::<f64>() {
                    return Some(v);
                }
            }
        }
    }
    lookup_scalar(prefixes, quads, ent_iri, pred_iri)
}

fn resolve_th_target(prefixes: &PrefixMap, default_target: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "self"
        || (!trimmed.contains(':')
            && !trimmed.starts_with("urn:")
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://"))
    {
        default_target.to_string()
    } else {
        prefixes.expand(trimmed)
    }
}

pub fn double_literal(value: f64) -> Literal {
    let lexical = if value == 0.0 {
        "0.0".to_string()
    } else if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    };
    Literal {
        lexical,
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    }
}

fn resolve_pred(prefixes: &PrefixMap, quads: &[Quad], ent: &str, raw: &str) -> String {
    let exp = prefixes.expand(raw);
    let want = local_name(raw);
    for q in quads {
        if term_iri(&q.s).as_deref() == Some(ent) && (q.p.0 == exp || local_name(&q.p.0) == want) {
            return q.p.0.clone();
        }
    }
    exp
}

pub(crate) fn term_iri(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}
