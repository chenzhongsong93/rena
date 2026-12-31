use crate::model::{CompiledWorldPackage, IsomorphicBenchmarkDraft, ProgressiveLevel};
use rena_world_spi::{
    ClockSpec, CrossingDirection, DimensionsSpec, FlowTemplate, MechanismBundle, SpiError,
    SpiResult, ThresholdRule, Truth4,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Compiles a domain-neutral `IsomorphicBenchmarkDraft` (`L1/L2`) into valid RDF Turtle
/// and a `MechanismBundle` ready for `WorldEngine::init_branch_from_turtle`.
pub fn compile_isomorphic_draft(
    draft: &IsomorphicBenchmarkDraft,
    base_ns: &str,
) -> SpiResult<CompiledWorldPackage> {
    if draft.contract != "rena-world-isomorphic-benchmark/1" {
        return Err(SpiError::ParseError(format!(
            "unsupported draft contract '{}'",
            draft.contract
        )));
    }
    if draft.benchmark_id.trim().is_empty() {
        return Err(SpiError::ParseError(
            "benchmark_id must be non-empty".into(),
        ));
    }

    let prefix = draft
        .prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("w")
        .to_string();
    validate_local_ident(&prefix, "prefix")?;

    let inv = collect_entities_and_stocks(draft)?;
    let property_units = collect_property_units(draft)?;
    let turtle = emit_turtle(draft, base_ns, &prefix, &inv)?;
    let flow_templates = compile_flows(draft)?;
    let threshold_rules = compile_thresholds(draft)?;
    let clock = draft.clock.clone().unwrap_or(ClockSpec {
        time_unit: "day".into(),
        integration_dt: 0.25,
        horizon_days: 20.0,
    });

    let mechanism_bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: draft.benchmark_id.clone(),
        dimensions: DimensionsSpec {
            base: draft.dimensions.base.clone(),
            conversions: Vec::new(),
            property_units,
        },
        clock,
        flow_templates,
        threshold_rules,
        action_schemas: draft.action_schemas.clone(),
        ..MechanismBundle::default()
    };

    let host_entities = inv
        .entities_by_type
        .get("Host")
        .cloned()
        .unwrap_or_default();
    let sanctuary_entities = inv
        .entities_by_type
        .get("Sanctuary")
        .cloned()
        .unwrap_or_default();

    Ok(CompiledWorldPackage {
        level: ProgressiveLevel::L2ExecutableBundle,
        benchmark_id: draft.benchmark_id.clone(),
        base_ns: base_ns.to_string(),
        prefix,
        turtle,
        mechanism_bundle,
        entities_by_type: inv.entities_by_type,
        host_entities,
        sanctuary_entities,
    })
}

/// Produces an alpha-renamed isomorphic copy of an `IsomorphicBenchmarkDraft` alongside its
/// original-to-alias symbol mapping.
pub fn anonymize_draft(
    draft: &IsomorphicBenchmarkDraft,
    alias_prefix: &str,
) -> (IsomorphicBenchmarkDraft, BTreeMap<String, String>) {
    let mut actor_map: BTreeMap<String, String> = BTreeMap::new();
    let mut claim_map: BTreeMap<String, String> = BTreeMap::new();
    let mut next_entity = 1usize;
    let mut next_claim = 1usize;

    let mut reg_entity = |name: &str| -> String {
        if let Some(existing) = actor_map.get(name) {
            return existing.clone();
        }
        let alias = format!("{alias_prefix}_E{next_entity:02}");
        next_entity += 1;
        actor_map.insert(name.to_string(), alias.clone());
        alias
    };
    let mut reg_claim = |name: &str| -> String {
        if let Some(existing) = claim_map.get(name) {
            return existing.clone();
        }
        let alias = format!("{alias_prefix}_C{next_claim:02}");
        next_claim += 1;
        claim_map.insert(name.to_string(), alias.clone());
        alias
    };

    let mut out = draft.clone();
    out.benchmark_id = format!("{}-anon", draft.benchmark_id);
    out.actors = draft.actors.iter().map(|a| reg_entity(a)).collect();

    let mut next_entity_types = BTreeMap::new();
    for (ent, tags) in &draft.entity_types {
        next_entity_types.insert(reg_entity(ent), tags.clone());
    }
    out.entity_types = next_entity_types;

    let mut next_stocks = BTreeMap::new();
    for (k, v) in &draft.initial_stocks {
        if let Some((ent, prop)) = k.split_once('.') {
            let e_alias = reg_entity(ent);
            next_stocks.insert(format!("{e_alias}.{prop}"), v.clone());
        } else {
            next_stocks.insert(k.clone(), v.clone());
        }
    }
    out.initial_stocks = next_stocks;

    out.initial_epistemic_ledger = draft
        .initial_epistemic_ledger
        .iter()
        .map(|entry| {
            let mut e = entry.clone();
            e.claim = reg_claim(&entry.claim);
            e.assertions = entry
                .assertions
                .iter()
                .map(|a| {
                    let mut ca = a.clone();
                    ca.holder = reg_entity(&a.holder);
                    ca
                })
                .collect();
            e
        })
        .collect();

    out.counterfactual_perturbations = draft
        .counterfactual_perturbations
        .iter()
        .map(|p| {
            let mut cp = p.clone();
            cp.events = p
                .events
                .iter()
                .map(|ev| {
                    let mut cev = ev.clone();
                    cev.actor = reg_entity(&ev.actor);
                    cev.target = if let Some((ent, prop)) = ev.target.split_once('.') {
                        format!("{}.{prop}", reg_entity(ent))
                    } else {
                        reg_entity(&ev.target)
                    };
                    cev.claim = ev.claim.as_ref().map(|c| reg_claim(c));
                    cev
                })
                .collect();
            cp
        })
        .collect();

    let mut next_defaults = BTreeMap::new();
    for (target, props) in &draft.default_scalars {
        let mapped_key = actor_map
            .get(target)
            .cloned()
            .unwrap_or_else(|| target.clone());
        next_defaults.insert(mapped_key, props.clone());
    }
    out.default_scalars = next_defaults;

    let mut mapping = BTreeMap::new();
    mapping.extend(actor_map);
    mapping.extend(claim_map);
    (out, mapping)
}

struct EntityInventory {
    actors: BTreeSet<String>,
    entity_types: BTreeMap<String, Vec<String>>,
    entities_by_type: BTreeMap<String, Vec<String>>,
    stocks_by_entity: BTreeMap<String, BTreeMap<String, f64>>,
    claims: BTreeMap<String, String>,
}

pub(crate) fn validate_local_ident(name: &str, kind: &str) -> SpiResult<()> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if !valid {
        return Err(SpiError::ParseError(format!(
            "invalid {kind} identifier '{name}'"
        )));
    }
    Ok(())
}

fn collect_entities_and_stocks(draft: &IsomorphicBenchmarkDraft) -> SpiResult<EntityInventory> {
    let mut actors = BTreeSet::new();
    let mut entity_types: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut stocks_by_entity: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    let mut claims = BTreeMap::new();

    for actor in &draft.actors {
        validate_local_ident(actor, "actor")?;
        actors.insert(actor.clone());
    }
    for (ent, tags) in &draft.entity_types {
        validate_local_ident(ent, "entity")?;
        let set = entity_types.entry(ent.clone()).or_default();
        for t in tags {
            validate_local_ident(t, "entity_type")?;
            set.insert(t.clone());
        }
    }
    for (key, spec) in &draft.initial_stocks {
        let (entity, prop) = key.split_once('.').ok_or_else(|| {
            SpiError::ParseError(format!("stock key '{key}' must follow Entity.property"))
        })?;
        validate_local_ident(entity, "entity")?;
        validate_local_ident(prop, "property")?;
        if !spec.value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "initial stock '{key}' is non-finite"
            )));
        }
        stocks_by_entity
            .entry(entity.to_string())
            .or_default()
            .insert(prop.to_string(), spec.value);
    }
    for entry in &draft.initial_epistemic_ledger {
        validate_local_ident(&entry.claim, "claim")?;
        Truth4::from_code(&entry.world_truth)?;
        claims.insert(entry.claim.clone(), entry.world_truth.clone());
        for assertion in &entry.assertions {
            validate_local_ident(&assertion.holder, "holder")?;
            Truth4::from_code(&assertion.truth)?;
            actors.insert(assertion.holder.clone());
        }
    }
    for p in &draft.counterfactual_perturbations {
        for ev in &p.events {
            validate_local_ident(&ev.actor, "perturbation actor")?;
            actors.insert(ev.actor.clone());
            if let Some(c) = &ev.claim {
                validate_local_ident(c, "perturbation claim")?;
                claims.entry(c.clone()).or_insert_with(|| "F".to_string());
            }
        }
    }

    let all_entities: BTreeSet<String> = actors
        .iter()
        .chain(entity_types.keys())
        .chain(stocks_by_entity.keys())
        .cloned()
        .collect();
    for entity in &all_entities {
        if let Some(ent_defaults) = draft.default_scalars.get(entity) {
            apply_default_scalars(&mut stocks_by_entity, entity, ent_defaults)?;
        }
        if let Some(tags) = entity_types.get(entity) {
            for tag in tags {
                if let Some(type_defaults) = draft.default_scalars.get(tag) {
                    apply_default_scalars(&mut stocks_by_entity, entity, type_defaults)?;
                }
            }
        }
    }

    let mut entity_types_vec: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut entities_by_type: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (ent, tags) in entity_types {
        let tag_vec: Vec<String> = tags.into_iter().collect();
        for t in &tag_vec {
            entities_by_type
                .entry(t.clone())
                .or_default()
                .push(ent.clone());
        }
        entity_types_vec.insert(ent, tag_vec);
    }
    for list in entities_by_type.values_mut() {
        list.sort();
    }

    Ok(EntityInventory {
        actors,
        entity_types: entity_types_vec,
        entities_by_type,
        stocks_by_entity,
        claims,
    })
}

fn apply_default_scalars(
    stocks_by_entity: &mut BTreeMap<String, BTreeMap<String, f64>>,
    entity: &str,
    defaults: &BTreeMap<String, f64>,
) -> SpiResult<()> {
    let slot = stocks_by_entity.entry(entity.to_string()).or_default();
    for (prop, &val) in defaults {
        validate_local_ident(prop, "default property")?;
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "default scalar '{entity}.{prop}' must be finite"
            )));
        }
        slot.entry(prop.clone()).or_insert(val);
    }
    Ok(())
}

fn collect_property_units(draft: &IsomorphicBenchmarkDraft) -> SpiResult<BTreeMap<String, String>> {
    let mut property_units: BTreeMap<String, String> = BTreeMap::new();
    for (key, spec) in &draft.initial_stocks {
        let (_, prop) = key.split_once('.').ok_or_else(|| {
            SpiError::ParseError(format!("stock key '{key}' must follow Entity.property"))
        })?;
        if let Some(prev) = property_units.get(prop) {
            if prev != &spec.unit {
                return Err(SpiError::UnitMismatch {
                    expected: prev.clone(),
                    actual: spec.unit.clone(),
                    context: format!("property '{prop}' across initial_stocks"),
                });
            }
        } else {
            property_units.insert(prop.to_string(), spec.unit.clone());
        }
    }
    Ok(property_units)
}

fn emit_turtle(
    draft: &IsomorphicBenchmarkDraft,
    base_ns: &str,
    prefix: &str,
    inv: &EntityInventory,
) -> SpiResult<String> {
    let mut ttl = String::new();
    writeln!(
        ttl,
        "@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ."
    )
    .unwrap();
    writeln!(ttl, "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .").unwrap();
    writeln!(ttl, "@prefix {prefix}: <{base_ns}> .").unwrap();
    writeln!(ttl, "@prefix cog: <urn:rena:cognition:> .\n").unwrap();

    let all_entities: BTreeSet<String> = inv
        .actors
        .iter()
        .chain(inv.entity_types.keys())
        .chain(inv.stocks_by_entity.keys())
        .cloned()
        .collect();

    for entity in &all_entities {
        let mut types = Vec::new();
        if inv.actors.contains(entity) {
            types.push(format!("{prefix}:Actor"));
        }
        if let Some(extra) = inv.entity_types.get(entity) {
            for t in extra {
                let tok = format!("{prefix}:{t}");
                if !types.contains(&tok) {
                    types.push(tok);
                }
            }
        }
        if types.is_empty() {
            types.push(format!("{prefix}:Entity"));
        }
        write!(ttl, "{prefix}:{entity} a {}", types.join(", ")).unwrap();
        if let Some(stocks) = inv.stocks_by_entity.get(entity) {
            for (prop, val) in stocks {
                write!(
                    ttl,
                    " ;\n    {prefix}:{prop} \"{}\"^^xsd:double",
                    fmt_double(*val)
                )
                .unwrap();
            }
        }
        writeln!(ttl, " .").unwrap();
    }

    writeln!(ttl).unwrap();
    for (claim, world_truth) in &inv.claims {
        writeln!(
            ttl,
            "{prefix}:{claim} a cog:Claim ;\n    cog:worldTruth \"{world_truth}\" ."
        )
        .unwrap();
    }

    writeln!(ttl).unwrap();
    let mut seq = 0usize;
    for entry in &draft.initial_epistemic_ledger {
        for assertion in &entry.assertions {
            seq += 1;
            writeln!(
                ttl,
                "{prefix}:Ep_{seq}_{} a cog:Assertion ;\n    cog:holder {prefix}:{} ;\n    cog:kind \"{}\" ;\n    cog:claim {prefix}:{} ;\n    cog:truth \"{}\" .",
                assertion.holder, assertion.holder, assertion.kind, entry.claim, assertion.truth
            )
            .unwrap();
        }
    }
    Ok(ttl)
}

fn compile_flows(draft: &IsomorphicBenchmarkDraft) -> SpiResult<Vec<FlowTemplate>> {
    draft
        .flow_templates
        .iter()
        .map(|flow| {
            let match_spec = flow.match_spec.clone().ok_or_else(|| {
                SpiError::ParseError(format!(
                    "flow_template '{}' missing declarative 'match' clause",
                    flow.id
                ))
            })?;
            Ok(FlowTemplate {
                id: flow.id.clone(),
                description: flow.description.clone(),
                match_spec,
                active_when: flow.active_when.clone(),
                rate_expression: flow.rate_expression.clone(),
                rate_unit: flow.rate_unit.clone(),
                outflow: flow.outflow.clone(),
                inflow: flow.inflow.clone(),
                ..FlowTemplate::default()
            })
        })
        .collect()
}

fn compile_thresholds(draft: &IsomorphicBenchmarkDraft) -> SpiResult<Vec<ThresholdRule>> {
    draft
        .threshold_rules
        .iter()
        .map(|rule| {
            let match_type = rule.match_type.clone().ok_or_else(|| {
                SpiError::ParseError(format!(
                    "threshold_rule '{}' missing declarative 'match_type'",
                    rule.id
                ))
            })?;
            let direction = match rule.direction.as_str() {
                "up_inclusive" => CrossingDirection::UpInclusive,
                "down_inclusive" => CrossingDirection::DownInclusive,
                other => {
                    return Err(SpiError::ParseError(format!(
                        "unsupported threshold direction '{other}'"
                    )));
                }
            };
            Ok(ThresholdRule {
                id: rule.id.clone(),
                match_type,
                condition: rule.condition.clone(),
                direction,
                emit_event: rule.emit_event.clone(),
                graph_effects: rule.graph_effects.clone(),
            })
        })
        .collect()
}

pub(crate) fn fmt_double(v: f64) -> String {
    if v == 0.0 {
        "0.0".to_string()
    } else if v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}
