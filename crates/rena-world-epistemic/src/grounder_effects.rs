use crate::eval::lookup_fact_value;
use crate::view::local_name;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    ActionArgValue, ActorView, CognitionAssertion, EpistemicKind, GraphEffect, SpiError, SpiResult,
    Truth4, WorldDelta, WriteGateKey, XSD_DOUBLE,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn apply_effect(
    view: &ActorView,
    report_view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    cur_time: f64,
    delta: &mut WorldDelta,
    effect: &GraphEffect,
    written: &mut Vec<WriteGateKey>,
) -> SpiResult<()> {
    match effect {
        GraphEffect::SetProperty {
            target,
            predicate,
            value,
        } => {
            let target_iri = resolve_arg_iri(view, args, target)?;
            let pred_iri = resolve_entity_pred(view, &target_iri, predicate);
            let resolved_val = resolve_effect_symbol(view, args, Some(&target_iri), value)?;
            replace_entity_quad(
                view,
                delta,
                &target_iri,
                &pred_iri,
                Term::NamedNode(NamedNode::new(resolved_val)),
                written,
            );
        }
        GraphEffect::SetScalar {
            target,
            stock,
            value,
        } => {
            if !value.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "SetScalar requires finite value".into(),
                ));
            }
            let target_iri = resolve_arg_iri(view, args, target)?;
            let pred_iri = resolve_entity_pred(view, &target_iri, stock);
            replace_entity_quad(
                view,
                delta,
                &target_iri,
                &pred_iri,
                double_term(*value),
                written,
            );
        }
        GraphEffect::SetRoutesFromStatus { from, value } => {
            let from_iri = resolve_arg_iri(view, args, from)?;
            let new_status_iri = resolve_value_iri(view, &from_iri, value);
            let mut routes = BTreeSet::new();
            for (s, p, o) in &view.visible_facts {
                if local_name(p) == "from" && o.as_str() == from_iri {
                    routes.insert(s.clone());
                }
            }
            for route_iri in routes {
                let status_pred = resolve_entity_pred(view, &route_iri, "status");
                replace_entity_quad(
                    view,
                    delta,
                    &route_iri,
                    &status_pred,
                    Term::NamedNode(NamedNode::new(new_status_iri.clone())),
                    written,
                );
            }
        }
        GraphEffect::JumpStock {
            target,
            stock,
            delta: fixed_delta,
            delta_param,
            delta_factor,
        } => {
            let target_iri = resolve_arg_iri(view, args, target)?;
            let pred_iri = resolve_entity_pred(view, &target_iri, stock);
            let current_val = lookup_fact_value(view, &target_iri, &pred_iri)
                .and_then(|s| s.parse::<f64>().ok())
                .ok_or_else(|| {
                    SpiError::UnknownProperty(format!("missing numeric stock {target_iri}.{stock}"))
                })?;
            let change = if let Some(d) = fixed_delta {
                *d
            } else if let Some(p_expr) = delta_param {
                let (sign, pname) = if let Some(rest) = p_expr.strip_prefix('-') {
                    (-1.0, rest.trim())
                } else if let Some(rest) = p_expr.strip_prefix('+') {
                    (1.0, rest.trim())
                } else {
                    (1.0, p_expr.trim())
                };
                let pval = args.get(pname).and_then(|v| v.as_f64()).ok_or_else(|| {
                    SpiError::PreconditionFailed(format!("missing numeric arg '{pname}'"))
                })?;
                sign * pval * delta_factor.unwrap_or(1.0)
            } else if let Some(factor) = delta_factor {
                current_val * factor
            } else {
                0.0
            };
            let next_val = current_val + change;
            if !next_val.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "jump_stock produced non-finite value".into(),
                ));
            }
            replace_entity_quad(
                view,
                delta,
                &target_iri,
                &pred_iri,
                double_term(next_val),
                written,
            );
        }
        GraphEffect::RecordReport {
            holder,
            claim,
            truth,
            source,
        } => {
            let holder_iri = resolve_effect_symbol(report_view, args, None, holder)?;
            let claim_iri = resolve_effect_symbol(report_view, args, Some(&holder_iri), claim)?;
            let source_iri = resolve_effect_symbol(report_view, args, Some(&holder_iri), source)?;
            let t_val = resolve_effect_truth(report_view, args, truth)?;
            delta.cognition_adds.push(CognitionAssertion {
                id: format!(
                    "urn:rena:cognition:report:{}:{}:{}",
                    report_view.current_time_bits,
                    local_name(&source_iri),
                    local_name(&claim_iri)
                ),
                holder: holder_iri,
                kind: EpistemicKind::Report,
                claim: claim_iri,
                truth: t_val,
                source: Some(source_iri),
                timestamp_key: Some(format!("{cur_time:.4}")),
            });
        }
    }
    Ok(())
}

pub(crate) fn resolve_entity_pred(view: &ActorView, entity_iri: &str, raw_pred: &str) -> String {
    let expanded = view.prefixes.expand(raw_pred);
    let want_local = local_name(raw_pred);
    for (s, p, _) in &view.visible_facts {
        if s == entity_iri && (p == &expanded || local_name(p) == want_local) {
            return p.clone();
        }
    }
    if expanded.starts_with("http://")
        || expanded.starts_with("https://")
        || expanded.starts_with("urn:")
    {
        return expanded;
    }
    if let Some(idx) = entity_iri.rfind([':', '#', '/']) {
        return format!("{}{want_local}", &entity_iri[..=idx]);
    }
    expanded
}

fn resolve_arg_iri(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param: &str,
) -> SpiResult<String> {
    let val = args
        .get(param)
        .ok_or_else(|| SpiError::PreconditionFailed(format!("missing arg '{param}'")))?;
    let sym = val
        .as_symbol()
        .ok_or_else(|| SpiError::PreconditionFailed(format!("arg '{param}' must be symbol")))?;
    Ok(view.prefixes.expand(sym))
}

fn resolve_value_iri(view: &ActorView, sibling_entity: &str, raw_val: &str) -> String {
    let expanded = view.prefixes.expand(raw_val);
    if expanded != raw_val {
        return expanded;
    }
    if let Some(idx) = sibling_entity.rfind([':', '#', '/']) {
        return format!("{}{}", &sibling_entity[..=idx], local_name(raw_val));
    }
    expanded
}

fn resolve_effect_symbol(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    fallback_sibling: Option<&str>,
    expr: &str,
) -> SpiResult<String> {
    if let Some(v) = args.get(expr) {
        let sym = v
            .as_symbol()
            .ok_or_else(|| SpiError::ParseError(format!("effect arg '{expr}' must be symbol")))?;
        return Ok(view.prefixes.expand(sym));
    }
    if !expr.contains("://") && !expr.starts_with("urn:") {
        if let Some((param, prop)) = expr.split_once('.') {
            if args.contains_key(param.trim()) {
                let ent = resolve_arg_iri(view, args, param.trim())?;
                let val = lookup_fact_value(view, &ent, prop.trim()).ok_or_else(|| {
                    SpiError::PreconditionFailed(format!("missing property '{expr}' in effect"))
                })?;
                return Ok(view.prefixes.expand(&val));
            }
        }
    }
    Ok(match fallback_sibling {
        Some(sib) => resolve_value_iri(view, sib, expr),
        None => view.prefixes.expand(expr),
    })
}

fn resolve_effect_truth(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    expr: &str,
) -> SpiResult<Truth4> {
    if let Some(v) = args.get(expr) {
        return v.as_truth();
    }
    if !expr.contains("://") && !expr.starts_with("urn:") {
        if let Some((param, prop)) = expr.split_once('.') {
            if args.contains_key(param.trim()) {
                let ent = resolve_arg_iri(view, args, param.trim())?;
                let val = lookup_fact_value(view, &ent, prop.trim()).ok_or_else(|| {
                    SpiError::PreconditionFailed(format!("missing truth property '{expr}'"))
                })?;
                return Truth4::from_code(&val);
            }
        }
    }
    Truth4::from_code(expr)
}

fn replace_entity_quad(
    view: &ActorView,
    delta: &mut WorldDelta,
    target_iri: &str,
    pred_iri: &str,
    new_object: Term,
    written: &mut Vec<WriteGateKey>,
) {
    let subj = Term::NamedNode(NamedNode::new(target_iri.to_string()));
    let pred_nn = NamedNode::new(pred_iri.to_string());
    let want_local = local_name(pred_iri);
    let mut existing = Vec::new();
    for (s, p, o) in &view.visible_facts {
        if s == target_iri && (p == pred_iri || local_name(p) == want_local) {
            existing.push((NamedNode::new(p.clone()), o.to_term()));
        }
    }
    written.push((subj.clone(), pred_nn.clone(), new_object.clone()));
    if existing.len() == 1 && existing[0].0 == pred_nn && existing[0].1 == new_object {
        return;
    }
    for (p_nn, old_o) in existing {
        delta
            .quad_deletes
            .push(Quad::triple(subj.clone(), p_nn, old_o));
    }
    delta
        .quad_inserts
        .push(Quad::triple(subj, pred_nn, new_object));
}

fn double_term(value: f64) -> Term {
    let lexical = if value == 0.0 {
        "0.0".to_string()
    } else if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    };
    Term::Literal(Literal {
        lexical,
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    })
}
