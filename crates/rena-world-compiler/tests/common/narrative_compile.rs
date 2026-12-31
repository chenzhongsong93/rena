use super::narrative_actions::assemble_action_schemas;
use super::narrative_anchors::{
    emit_anchors, emit_relationships, validate_relationships_and_anchors,
};
use super::narrative_emit::{
    compile_timer_mechanisms, emit_actors, emit_clue_assertions, emit_clues, emit_doors,
    emit_extra_stocks, emit_items, emit_locations, emit_timer_entity, emit_turtle_header,
    validate_dim_atom,
};
use super::narrative_model::{
    CompiledNarrativeMutation, NarrativeWorldDraft, NarrativeWorldMutation,
    NARRATIVE_MUTATION_CONTRACT_V1, NARRATIVE_WORLD_CONTRACT_V1,
};
use super::validate_local_ident;
use rena_world_compiler::{CompiledWorldPackage, ProgressiveLevel};
use rena_world_spi::{
    ClockSpec, CognitionAssertion, DimensionVector, DimensionsSpec, EpistemicKind, FlowTemplate,
    MechanismBundle, MechanismPatch, SpiError, SpiResult, ThresholdRule, Truth4,
};
use std::collections::{BTreeMap, BTreeSet};

/// Compiles a generic `rena-narrative-world/1` draft (actors, locations, doors, items, clues,
/// timers, flows, triggers, actions) into RDF Turtle and an executable `MechanismBundle`.
pub fn compile_narrative_world(
    draft: &NarrativeWorldDraft,
    base_ns: &str,
) -> SpiResult<CompiledWorldPackage> {
    if draft.contract != NARRATIVE_WORLD_CONTRACT_V1 {
        return Err(SpiError::ParseError(format!(
            "unsupported narrative contract '{}' (expected '{NARRATIVE_WORLD_CONTRACT_V1}')",
            draft.contract
        )));
    }
    if draft.world_id.trim().is_empty() {
        return Err(SpiError::ParseError("world_id must be non-empty".into()));
    }
    let prefix = draft
        .prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("n")
        .to_string();
    validate_local_ident(&prefix, "prefix")?;

    let clock = draft.clock.clone().unwrap_or(ClockSpec {
        time_unit: "min".into(),
        integration_dt: 0.25,
        horizon_days: 30.0,
    });
    if !clock.integration_dt.is_finite()
        || clock.integration_dt <= 0.0
        || !clock.horizon_days.is_finite()
        || clock.horizon_days < 0.0
    {
        return Err(SpiError::InvalidDimension(
            "narrative clock requires positive dt and finite non-negative horizon".into(),
        ));
    }

    let sets = validate_world_references(draft)?;
    let mut base_dims = BTreeSet::new();
    for b in &draft.dimensions.base {
        validate_dim_atom(b, &mut base_dims)?;
    }
    validate_dim_atom(&clock.time_unit, &mut base_dims)?;

    let mut property_units: BTreeMap<String, String> = BTreeMap::new();
    let mut ttl = String::new();
    emit_turtle_header(&mut ttl, &prefix, base_ns);

    let mut entities_by_type: BTreeMap<String, Vec<String>> = BTreeMap::new();
    emit_locations(
        &mut ttl,
        &prefix,
        &draft.locations,
        &mut entities_by_type,
        &mut property_units,
        &mut base_dims,
    )?;
    emit_actors(
        &mut ttl,
        &prefix,
        &draft.actors,
        &mut entities_by_type,
        &mut property_units,
        &mut base_dims,
    )?;
    emit_doors(
        &mut ttl,
        &prefix,
        &draft.doors,
        &mut entities_by_type,
        &mut property_units,
        &mut base_dims,
    )?;
    emit_items(
        &mut ttl,
        &prefix,
        &draft.items,
        &mut entities_by_type,
        &mut property_units,
        &mut base_dims,
    )?;
    emit_clues(&mut ttl, &prefix, &draft.clues, &mut entities_by_type)?;
    emit_relationships(
        &mut ttl,
        &prefix,
        &draft.relationships,
        &mut entities_by_type,
        &mut property_units,
        &mut base_dims,
    )?;
    emit_anchors(&mut ttl, &prefix, &draft.anchors, &mut entities_by_type)?;

    let mut flow_templates = draft.flows.clone();
    let mut threshold_rules = draft.triggers.clone();
    for t in &draft.timers {
        emit_timer_entity(
            &mut ttl,
            &prefix,
            t,
            &mut entities_by_type,
            &mut property_units,
            &mut base_dims,
        )?;
        let (tf, th) = compile_timer_mechanisms(&prefix, &clock.time_unit, t)?;
        flow_templates.push(tf);
        threshold_rules.push(th);
    }

    emit_extra_stocks(
        &mut ttl,
        &prefix,
        &draft.stocks,
        &sets.all_entities,
        &mut property_units,
        &mut base_dims,
    )?;

    emit_clue_assertions(&mut ttl, &prefix, &draft.clues)?;

    let action_schemas = assemble_action_schemas(draft, &prefix)?;
    for f in &flow_templates {
        DimensionVector::parse(&f.rate_unit)?;
    }
    for act in &action_schemas {
        for p in &act.parameters {
            if let Some(u) = &p.unit {
                let _ = DimensionVector::parse(u)?;
            }
            if let Some(dom) = &p.domain {
                dom.enumerate(64)?;
            }
        }
    }

    for list in entities_by_type.values_mut() {
        list.sort();
        list.dedup();
    }

    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: draft.world_id.clone(),
        dimensions: DimensionsSpec {
            base: base_dims.into_iter().collect(),
            conversions: Vec::new(),
            property_units,
        },
        clock,
        flow_templates,
        threshold_rules,
        action_schemas,
        anchors: draft.anchors.clone(),
        ..MechanismBundle::default()
    };

    Ok(CompiledWorldPackage {
        level: ProgressiveLevel::L2ExecutableBundle,
        benchmark_id: draft.world_id.clone(),
        base_ns: base_ns.to_string(),
        prefix,
        turtle: ttl,
        mechanism_bundle: bundle,
        entities_by_type,
        host_entities: Vec::new(),
        sanctuary_entities: Vec::new(),
    })
}

/// Compiles a `rena-narrative-mutation/1` incremental payload into Turtle inserts, scalar/property
/// updates, direct `CognitionAssertion` entries, and an optional validated `MechanismPatch`.
pub fn compile_narrative_mutation(
    mutation: &NarrativeWorldMutation,
    base_ns: &str,
    prefix: &str,
    time_unit: &str,
    current_time: f64,
) -> SpiResult<CompiledNarrativeMutation> {
    if mutation.contract != NARRATIVE_MUTATION_CONTRACT_V1 {
        return Err(SpiError::ParseError(format!(
            "unsupported mutation contract '{}'",
            mutation.contract
        )));
    }
    validate_local_ident(prefix, "prefix")?;

    let mut ttl = String::new();
    emit_turtle_header(&mut ttl, prefix, base_ns);
    let mut dummy_types = BTreeMap::new();
    let mut added_units = BTreeMap::new();
    let mut added_dims = BTreeSet::new();

    emit_locations(
        &mut ttl,
        prefix,
        &mutation.add_locations,
        &mut dummy_types,
        &mut added_units,
        &mut added_dims,
    )?;
    emit_actors(
        &mut ttl,
        prefix,
        &mutation.add_actors,
        &mut dummy_types,
        &mut added_units,
        &mut added_dims,
    )?;
    emit_doors(
        &mut ttl,
        prefix,
        &mutation.add_doors,
        &mut dummy_types,
        &mut added_units,
        &mut added_dims,
    )?;
    emit_items(
        &mut ttl,
        prefix,
        &mutation.add_items,
        &mut dummy_types,
        &mut added_units,
        &mut added_dims,
    )?;
    emit_clues(&mut ttl, prefix, &mutation.add_clues, &mut dummy_types)?;
    emit_relationships(
        &mut ttl,
        prefix,
        &mutation.add_relationships,
        &mut dummy_types,
        &mut added_units,
        &mut added_dims,
    )?;
    emit_anchors(&mut ttl, prefix, &mutation.add_anchors, &mut dummy_types)?;

    let mut timer_flows = Vec::new();
    let mut timer_thresholds = Vec::new();
    for t in &mutation.add_timers {
        emit_timer_entity(
            &mut ttl,
            prefix,
            t,
            &mut dummy_types,
            &mut added_units,
            &mut added_dims,
        )?;
        let (tf, th) = compile_timer_mechanisms(prefix, time_unit, t)?;
        timer_flows.push(tf);
        timer_thresholds.push(th);
    }

    let has_new_entities = !(mutation.add_locations.is_empty()
        && mutation.add_actors.is_empty()
        && mutation.add_doors.is_empty()
        && mutation.add_items.is_empty()
        && mutation.add_clues.is_empty()
        && mutation.add_timers.is_empty()
        && mutation.add_relationships.is_empty()
        && mutation.add_anchors.is_empty());

    let turtle_inserts = if has_new_entities { ttl } else { String::new() };

    let mut double_updates = Vec::new();
    for (k, spec) in &mutation.set_stocks {
        let (ent, prop) = k.split_once('.').ok_or_else(|| {
            SpiError::ParseError(format!("set_stocks key '{k}' must follow Entity.property"))
        })?;
        validate_local_ident(prop, "stock property")?;
        if !spec.value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "set_stocks '{k}' must be finite"
            )));
        }
        double_updates.push((
            expand_symbol(prefix, base_ns, ent),
            expand_symbol(prefix, base_ns, prop),
            spec.value,
        ));
    }

    let mut property_updates = Vec::new();
    for upd in &mutation.set_properties {
        property_updates.push((
            expand_symbol(prefix, base_ns, &upd.subject),
            expand_symbol(prefix, base_ns, &upd.predicate),
            expand_symbol(prefix, base_ns, &upd.value),
        ));
    }

    let mut cognition_adds = Vec::new();
    let mut seq = 0usize;
    let time_bits = current_time.to_bits();
    for clue in &mutation.add_clues {
        let claim_iri = expand_symbol(prefix, base_ns, &clue.id);
        for a in &clue.assertions {
            seq += 1;
            let holder_iri = expand_symbol(prefix, base_ns, &a.holder);
            cognition_adds.push(CognitionAssertion {
                id: format!("urn:rena:cognition:mut:{time_bits}:{seq}:{}", a.holder),
                holder: holder_iri,
                kind: EpistemicKind::parse_kind(&a.kind)?,
                claim: claim_iri.clone(),
                truth: Truth4::from_code(&a.truth)?,
                source: None,
                timestamp_key: Some(format!("{current_time:.4}")),
            });
        }
    }
    for a in &mutation.add_assertions {
        seq += 1;
        validate_local_ident(&a.holder, "assertion holder")?;
        cognition_adds.push(CognitionAssertion {
            id: format!("urn:rena:cognition:mut:{time_bits}:{seq}:{}", a.holder),
            holder: expand_symbol(prefix, base_ns, &a.holder),
            kind: EpistemicKind::parse_kind(&a.kind)?,
            claim: expand_symbol(prefix, base_ns, &a.claim),
            truth: Truth4::from_code(&a.truth)?,
            source: None,
            timestamp_key: Some(format!("{current_time:.4}")),
        });
    }

    let mechanism_patch = merge_mutation_patch(
        mutation.mechanism_patch.as_ref(),
        added_dims,
        added_units,
        timer_flows,
        timer_thresholds,
    );

    Ok(CompiledNarrativeMutation {
        turtle_inserts,
        double_updates,
        property_updates,
        cognition_adds,
        mechanism_patch,
    })
}

fn merge_mutation_patch(
    explicit: Option<&MechanismPatch>,
    timer_dims: BTreeSet<String>,
    timer_units: BTreeMap<String, String>,
    timer_flows: Vec<FlowTemplate>,
    timer_thresholds: Vec<ThresholdRule>,
) -> Option<MechanismPatch> {
    if explicit.is_none() && timer_flows.is_empty() && timer_thresholds.is_empty() {
        return None;
    }
    let mut patch = explicit.cloned().unwrap_or(MechanismPatch {
        patch_id: "narrative-mutation-timers".into(),
        ..MechanismPatch::default()
    });
    for d in timer_dims {
        if !patch.added_dimensions.contains(&d) {
            patch.added_dimensions.push(d);
        }
    }
    for (k, v) in timer_units {
        patch.added_property_units.entry(k).or_insert(v);
    }
    patch.added_flows.extend(timer_flows);
    patch.added_thresholds.extend(timer_thresholds);
    Some(patch)
}

struct WorldIdSets {
    all_entities: BTreeSet<String>,
}

fn validate_world_references(draft: &NarrativeWorldDraft) -> SpiResult<WorldIdSets> {
    let locs = collect_unique_ids(draft.locations.iter().map(|x| x.id.as_str()), "location")?;
    let actors = collect_unique_ids(draft.actors.iter().map(|x| x.id.as_str()), "actor")?;
    let doors = collect_unique_ids(draft.doors.iter().map(|x| x.id.as_str()), "door")?;
    let items = collect_unique_ids(draft.items.iter().map(|x| x.id.as_str()), "item")?;
    let clues = collect_unique_ids(draft.clues.iter().map(|x| x.id.as_str()), "clue")?;
    let timers = collect_unique_ids(draft.timers.iter().map(|x| x.id.as_str()), "timer")?;

    for a in &draft.actors {
        require_opt_ref(a.location.as_deref(), &locs, "actor location")?;
    }
    for d in &draft.doors {
        require_ref(&d.from, &locs, "door from location")?;
        require_ref(&d.to, &locs, "door to location")?;
        require_opt_ref(d.key_item.as_deref(), &items, "door key_item")?;
        require_opt_ref(d.required_claim.as_deref(), &clues, "door required_claim")?;
    }
    for it in &draft.items {
        require_opt_ref(it.location.as_deref(), &locs, "item location")?;
        require_opt_ref(it.owner.as_deref(), &actors, "item owner")?;
        require_opt_ref(it.unlocks_door.as_deref(), &doors, "item unlocks_door")?;
        require_opt_ref(it.combines_with.as_deref(), &items, "item combines_with")?;
        require_opt_ref(it.combines_into.as_deref(), &items, "item combines_into")?;
    }
    for cl in &draft.clues {
        Truth4::from_code(&cl.world_truth)?;
        require_opt_ref(cl.location.as_deref(), &locs, "clue location")?;
        if let Some(dt) = &cl.discoverable_truth {
            Truth4::from_code(dt)?;
        }
        for a in &cl.assertions {
            validate_local_ident(&a.holder, "assertion holder")?;
            Truth4::from_code(&a.truth)?;
        }
    }
    for t in &draft.timers {
        require_opt_ref(t.location.as_deref(), &locs, "timer location")?;
    }

    let all_entities = locs
        .into_iter()
        .chain(actors)
        .chain(doors)
        .chain(items)
        .chain(clues)
        .chain(timers)
        .collect();
    let all_entities = validate_relationships_and_anchors(draft, &all_entities)?;
    Ok(WorldIdSets { all_entities })
}

fn collect_unique_ids<'a, I: Iterator<Item = &'a str>>(
    ids: I,
    kind: &str,
) -> SpiResult<BTreeSet<String>> {
    let mut set = BTreeSet::new();
    for id in ids {
        validate_local_ident(id, kind)?;
        if !set.insert(id.to_string()) {
            return Err(SpiError::ParseError(format!(
                "duplicate {kind} id '{id}' in narrative draft"
            )));
        }
    }
    Ok(set)
}

fn require_ref(id: &str, set: &BTreeSet<String>, ctx: &str) -> SpiResult<()> {
    validate_local_ident(id, ctx)?;
    if !set.contains(id) {
        return Err(SpiError::UnknownEntity(format!(
            "unknown entity '{id}' in {ctx}"
        )));
    }
    Ok(())
}

fn require_opt_ref(id: Option<&str>, set: &BTreeSet<String>, ctx: &str) -> SpiResult<()> {
    if let Some(v) = id {
        require_ref(v, set, ctx)?;
    }
    Ok(())
}

fn expand_symbol(prefix: &str, base_ns: &str, raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("urn:") {
        return raw.to_string();
    }
    let pre = format!("{prefix}:");
    if let Some(rest) = raw.strip_prefix(&pre) {
        return format!("{base_ns}{rest}");
    }
    format!("{base_ns}{raw}")
}
