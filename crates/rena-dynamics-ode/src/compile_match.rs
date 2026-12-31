use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    CompiledDynamics, DimensionRegistry, DimensionVector, FlowTemplate, PrefixMap, SpiError,
    SpiResult, StockKey, WorldView,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn expand_prop_with_entity_ns(
    prefixes: &PrefixMap,
    entity_iri: &str,
    raw_prop: &str,
) -> String {
    let expanded = prefixes.expand(raw_prop);
    if expanded.starts_with("http://")
        || expanded.starts_with("https://")
        || expanded.starts_with("urn:")
    {
        return expanded;
    }
    if let Some(idx) = entity_iri.rfind([':', '#', '/']) {
        return format!("{}{raw_prop}", &entity_iri[..=idx]);
    }
    expanded
}

pub fn local_name(iri: &str) -> &str {
    match iri.rfind([':', '#', '/']) {
        Some(idx) => &iri[idx + 1..],
        None => iri,
    }
}

pub fn lookup_entity_scalar(
    compiled: &CompiledDynamics,
    stocks: &BTreeMap<StockKey, f64>,
    entity_iri: &str,
    prop_name: &str,
) -> SpiResult<f64> {
    let expanded = expand_prop_with_entity_ns(&compiled.prefixes, entity_iri, prop_name);
    let key = StockKey {
        entity: entity_iri.to_string(),
        property: expanded.clone(),
    };
    if let Some(val) = stocks.get(&key) {
        return Ok(*val);
    }
    for (sk, val) in stocks {
        if sk.entity == entity_iri && local_name(&sk.property) == local_name(prop_name) {
            return Ok(*val);
        }
    }
    if let Some(props) = compiled.entity_scalars.get(entity_iri) {
        if let Some(v) = props.get(&expanded) {
            return Ok(*v);
        }
        let target_local = local_name(prop_name);
        for (p, v) in props {
            if local_name(p) == target_local {
                return Ok(*v);
            }
        }
    }
    Err(SpiError::UnknownProperty(format!(
        "scalar property '{prop_name}' not found on '{entity_iri}'"
    )))
}

pub type ScalarMap = BTreeMap<String, BTreeMap<String, f64>>;
pub type StringMap = BTreeMap<String, BTreeMap<String, String>>;
pub type MultiStringMap = BTreeMap<String, BTreeMap<String, Vec<String>>>;

pub fn index_quads(quads: &[Quad]) -> SpiResult<(ScalarMap, StringMap, MultiStringMap)> {
    let mut scalars: ScalarMap = BTreeMap::new();
    let mut strings: StringMap = BTreeMap::new();
    let mut multi: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for Quad { s, p, o, .. } in quads {
        let s_iri = term_to_string(s);
        let p_iri = p.0.clone();
        match o {
            Term::Literal(ref lit) => {
                if let Ok(num) = lit.lexical.parse::<f64>() {
                    if !num.is_finite() {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "entity {s_iri} property {p_iri} is non-finite"
                        )));
                    }
                    scalars.entry(s_iri).or_default().insert(p_iri, num);
                } else {
                    strings
                        .entry(s_iri.clone())
                        .or_default()
                        .insert(p_iri.clone(), lit.lexical.clone());
                    multi
                        .entry(s_iri)
                        .or_default()
                        .entry(p_iri)
                        .or_default()
                        .insert(lit.lexical.clone());
                }
            }
            Term::NamedNode(ref nn) => {
                strings
                    .entry(s_iri.clone())
                    .or_default()
                    .insert(p_iri.clone(), nn.0.clone());
                multi
                    .entry(s_iri)
                    .or_default()
                    .entry(p_iri)
                    .or_default()
                    .insert(nn.0.clone());
            }
            _ => {}
        }
    }
    let multi_vec = multi
        .into_iter()
        .map(|(s, pm)| {
            (
                s,
                pm.into_iter()
                    .map(|(p, set)| (p, set.into_iter().collect()))
                    .collect(),
            )
        })
        .collect();
    Ok((scalars, strings, multi_vec))
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
pub fn resolve_bindings(
    view: &dyn WorldView,
    quads: &[Quad],
    prefixes: &PrefixMap,
    matched_entity: &str,
    var_name: &str,
    bindings: &BTreeMap<String, String>,
    bare_targets: &BTreeSet<String>,
    agg_targets: &BTreeSet<String>,
    ctx: &str,
) -> SpiResult<Option<(BTreeMap<String, String>, BTreeMap<String, Vec<String>>)>> {
    let mut single = BTreeMap::from([
        ("self".to_string(), matched_entity.to_string()),
        (var_name.to_string(), matched_entity.to_string()),
    ]);
    let mut multi: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pending = bindings.clone();

    for _pass in 0..=bindings.len() {
        if pending.is_empty() {
            break;
        }
        let mut progressed = false;
        let keys: Vec<String> = pending.keys().cloned().collect();
        for alias in keys {
            let expr = pending[&alias].clone();
            let (lhs_var, reverse, pred) = parse_binding_spec(&expr, var_name)?;
            let Some(anchor) = single.get(&lhs_var).cloned() else {
                continue;
            };
            pending.remove(&alias);
            progressed = true;

            let pred_iri = prefixes.expand(&pred);
            let targets = lookup_all_targets(view, quads, &anchor, &pred_iri, reverse);
            let needs_single = bare_targets.contains(&alias);
            let used_in_agg = agg_targets.contains(&alias);

            if targets.is_empty() {
                if used_in_agg && !needs_single {
                    multi.insert(alias, Vec::new());
                } else {
                    return Ok(None);
                }
            } else if targets.len() > 1 {
                if needs_single {
                    return Err(SpiError::ParseError(format!(
                        "{ctx}: binding '{alias}' on '{matched_entity}' matched {} targets; wrap with sum/avg/count/min/max instead of bare '{alias}.prop'",
                        targets.len()
                    )));
                }
                multi.insert(alias, targets);
            } else if used_in_agg && !needs_single {
                multi.insert(alias, targets);
            } else {
                single.insert(alias, targets.into_iter().next().expect("len == 1"));
            }
        }
        if !progressed {
            break;
        }
    }

    if let Some((alias, spec)) = pending.into_iter().next() {
        return Err(SpiError::UnknownEntity(format!(
            "{ctx}: cannot resolve binding anchor for '{alias}' ({spec})"
        )));
    }
    Ok(Some((single, multi)))
}

fn parse_binding_spec(spec: &str, default_var: &str) -> SpiResult<(String, bool, String)> {
    let trimmed = spec.trim();
    for (sep, rev) in [("<-", true), ("->", false)] {
        if let Some((lhs, rhs)) = trimmed.split_once(sep) {
            let var = lhs.trim().trim_start_matches('?');
            let pred = rhs.trim();
            if pred.is_empty() {
                return Err(SpiError::ParseError(format!("empty predicate in '{spec}'")));
            }
            return Ok((
                if var.is_empty() {
                    default_var.into()
                } else {
                    var.into()
                },
                rev,
                pred.to_string(),
            ));
        }
    }
    Ok((default_var.to_string(), false, trimmed.to_string()))
}

fn lookup_all_targets(
    view: &dyn WorldView,
    quads: &[Quad],
    anchor: &str,
    pred_iri: &str,
    reverse: bool,
) -> Vec<String> {
    let mut set = BTreeSet::new();
    let want_local = local_name(pred_iri);
    if !reverse {
        for t in view.object_values(anchor, pred_iri) {
            set.insert(term_to_string(&t));
        }
        if set.is_empty() {
            for q in quads {
                if term_to_string(&q.s) == anchor && local_name(&q.p.0) == want_local {
                    set.insert(term_to_string(&q.o));
                }
            }
        }
    } else {
        for q in quads {
            if (q.p.0 == pred_iri || local_name(&q.p.0) == want_local)
                && term_to_string(&q.o) == anchor
            {
                set.insert(term_to_string(&q.s));
            }
        }
    }
    set.into_iter().collect()
}

pub fn entity_has_status(
    entity_strings: &StringMap,
    entity_multi: &MultiStringMap,
    entity_iri: &str,
    prefixes: &PrefixMap,
    expected_expanded: &str,
) -> bool {
    if let Some(m) = entity_multi.get(entity_iri) {
        for (p, vals) in m {
            if local_name(p) == "status"
                && vals.iter().any(|v| prefixes.expand(v) == expected_expanded)
            {
                return true;
            }
        }
    }
    entity_strings.get(entity_iri).is_some_and(|props| {
        props
            .iter()
            .any(|(p, v)| local_name(p) == "status" && prefixes.expand(v) == expected_expanded)
    })
}

pub fn entity_matches_required_props(
    scalars: &ScalarMap,
    multi: &MultiStringMap,
    entity_iri: &str,
    prefixes: &PrefixMap,
    reqs: &BTreeMap<String, String>,
) -> bool {
    for (raw_pred, raw_expected) in reqs {
        let want_pred = prefixes.expand(raw_pred);
        let want_local = local_name(raw_pred);
        let want_val = prefixes.expand(raw_expected);
        let mut matched = multi.get(entity_iri).is_some_and(|m| {
            m.iter().any(|(p, vals)| {
                (p == &want_pred || local_name(p) == want_local)
                    && vals
                        .iter()
                        .any(|v| v == raw_expected || prefixes.expand(v) == want_val)
            })
        });
        if !matched {
            if let Ok(exp_num) = raw_expected.trim().parse::<f64>() {
                if exp_num.is_finite() {
                    matched = scalars.get(entity_iri).is_some_and(|sc| {
                        sc.iter().any(|(p, &v)| {
                            (p == &want_pred || local_name(p) == want_local)
                                && (v - exp_num).abs() <= 1e-12
                        })
                    });
                }
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

pub fn build_registry(view: &dyn WorldView) -> SpiResult<DimensionRegistry> {
    if let Some(bundle) = view.mechanisms() {
        if !bundle.dimensions.base.is_empty() {
            return DimensionRegistry::from_bases(
                bundle.dimensions.base.iter().cloned(),
                bundle.dimensions.conversions.clone(),
            );
        }
    }
    Ok(DimensionRegistry::default())
}

pub fn preseed_property_units(
    view: &dyn WorldView,
) -> SpiResult<BTreeMap<String, DimensionVector>> {
    let mut out = BTreeMap::new();
    if let Some(bundle) = view.mechanisms() {
        for (prop, unit_spec) in &bundle.dimensions.property_units {
            out.insert(
                local_name(prop).to_string(),
                DimensionVector::parse(unit_spec)?,
            );
        }
    }
    Ok(out)
}

pub fn term_to_string(term: &Term) -> String {
    match term {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(t) => format!("{t:?}"),
    }
}

pub fn default_match_var(entity_type: &str, tpl: &FlowTemplate) -> String {
    if let Some(v) = tpl
        .match_spec
        .var
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return v.to_string();
    }
    if let Some(rhs) = tpl.match_spec.bindings.values().next() {
        let var = rhs
            .split("->")
            .next()
            .unwrap_or(rhs)
            .split("<-")
            .next()
            .unwrap_or(rhs);
        let v = var.trim().trim_start_matches('?');
        if !v.is_empty() {
            return v.to_string();
        }
    }
    for ep in [tpl.outflow.as_ref(), tpl.inflow.as_ref()]
        .into_iter()
        .flatten()
    {
        if !tpl.match_spec.bindings.contains_key(&ep.target) {
            return ep.target.clone();
        }
    }
    match local_name(entity_type) {
        "SupplyRoute" => "route".into(),
        "MilitaryCamp" => "camp".into(),
        "SupplyDepot" => "depot".into(),
        other => other.to_ascii_lowercase(),
    }
}
