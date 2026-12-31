use super::narrative_model::{
    NarrativeActorSpec, NarrativeClueSpec, NarrativeDoorSpec, NarrativeItemSpec,
    NarrativeLocationSpec, NarrativeTimerSpec,
};
use super::{fmt_double, validate_local_ident};
use rena_world_compiler::DraftStockSpec;
use rena_world_spi::{
    CrossingDirection, DimensionVector, EpistemicKind, FlowEndpoint, FlowMatch, FlowTemplate,
    SpiError, SpiResult, ThresholdRule, Truth4,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub(crate) fn emit_turtle_header(ttl: &mut String, prefix: &str, base_ns: &str) {
    writeln!(
        ttl,
        "@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ."
    )
    .unwrap();
    writeln!(
        ttl,
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> ."
    )
    .unwrap();
    writeln!(ttl, "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .").unwrap();
    writeln!(
        ttl,
        "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> ."
    )
    .unwrap();
    writeln!(ttl, "@prefix {prefix}: <{base_ns}> .").unwrap();
    writeln!(ttl, "@prefix cog: <urn:rena:cognition:> .\n").unwrap();
    writeln!(
        ttl,
        "{prefix}:atLocation rdfs:subPropertyOf rmeta:coPresence ."
    )
    .unwrap();
    writeln!(
        ttl,
        "{prefix}:belongsTo rdfs:subPropertyOf rmeta:membership ."
    )
    .unwrap();
    writeln!(ttl, "{prefix}:Actor rdfs:subClassOf rmeta:Perspective .\n").unwrap();
}

pub(crate) fn emit_locations(
    ttl: &mut String,
    p: &str,
    items: &[NarrativeLocationSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    for loc in items {
        validate_local_ident(&loc.id, "location")?;
        let mut types = vec![format!("{p}:Location")];
        record_type(by_type, "Location", &loc.id);
        for t in &loc.tags {
            validate_local_ident(t, "location tag")?;
            types.push(format!("{p}:{t}"));
            record_type(by_type, t, &loc.id);
        }
        write!(ttl, "{p}:{} a {}", loc.id, types.join(", ")).unwrap();
        if let Some(st) = &loc.status {
            validate_local_ident(st, "location status")?;
            write!(ttl, " ;\n    {p}:status {p}:{st}").unwrap();
        }
        emit_props_and_stocks(ttl, p, &loc.properties, &loc.stocks, prop_units, dims)?;
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_actors(
    ttl: &mut String,
    p: &str,
    items: &[NarrativeActorSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    for act in items {
        validate_local_ident(&act.id, "actor")?;
        let mut types = vec![format!("{p}:Actor")];
        record_type(by_type, "Actor", &act.id);
        for r in &act.roles {
            validate_local_ident(r, "actor role")?;
            types.push(format!("{p}:{r}"));
            record_type(by_type, r, &act.id);
        }
        write!(ttl, "{p}:{} a {}", act.id, types.join(", ")).unwrap();
        if let Some(loc) = &act.location {
            validate_local_ident(loc, "actor location")?;
            write!(ttl, " ;\n    {p}:atLocation {p}:{loc}").unwrap();
        }
        if let Some(fac) = &act.faction {
            validate_local_ident(fac, "actor faction")?;
            write!(ttl, " ;\n    {p}:belongsTo {p}:{fac}").unwrap();
        }
        if let Some(st) = &act.status {
            validate_local_ident(st, "actor status")?;
            write!(ttl, " ;\n    {p}:status {p}:{st}").unwrap();
        }
        emit_props_and_stocks(ttl, p, &act.properties, &act.stocks, prop_units, dims)?;
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_doors(
    ttl: &mut String,
    p: &str,
    items: &[NarrativeDoorSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    for d in items {
        validate_local_ident(&d.id, "door")?;
        validate_local_ident(&d.from, "door from")?;
        validate_local_ident(&d.to, "door to")?;
        record_type(by_type, "Door", &d.id);
        let lock_val = if d.locked { "Locked" } else { "Unlocked" };
        let bidir_val = if d.bidirectional { "True" } else { "False" };
        write!(
            ttl,
            "{p}:{} a {p}:Door ;\n    {p}:fromLocation {p}:{} ;\n    {p}:toLocation {p}:{} ;\n    {p}:bidirectional {p}:{bidir_val} ;\n    {p}:lockState {p}:{lock_val}",
            d.id, d.from, d.to
        )
        .unwrap();
        if let Some(k) = &d.key_item {
            validate_local_ident(k, "door key_item")?;
            write!(ttl, " ;\n    {p}:requiredKey {p}:{k}").unwrap();
        }
        if let Some(c) = &d.required_claim {
            validate_local_ident(c, "door required_claim")?;
            write!(ttl, " ;\n    {p}:requiredClaim {p}:{c}").unwrap();
        }
        if let Some(st) = &d.status {
            validate_local_ident(st, "door status")?;
            write!(ttl, " ;\n    {p}:status {p}:{st}").unwrap();
        }
        emit_props_and_stocks(ttl, p, &d.properties, &d.stocks, prop_units, dims)?;
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_items(
    ttl: &mut String,
    p: &str,
    items: &[NarrativeItemSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    for it in items {
        validate_local_ident(&it.id, "item")?;
        let mut types = vec![format!("{p}:Item")];
        record_type(by_type, "Item", &it.id);
        for t in &it.tags {
            validate_local_ident(t, "item tag")?;
            types.push(format!("{p}:{t}"));
            record_type(by_type, t, &it.id);
        }
        write!(ttl, "{p}:{} a {}", it.id, types.join(", ")).unwrap();
        let owner = it.owner.as_deref().unwrap_or("NoOwner");
        validate_local_ident(owner, "item owner")?;
        write!(ttl, " ;\n    {p}:owner {p}:{owner}").unwrap();
        if let Some(loc) = &it.location {
            validate_local_ident(loc, "item location")?;
            write!(ttl, " ;\n    {p}:atLocation {p}:{loc}").unwrap();
        } else if it.owner.is_some() {
            write!(ttl, " ;\n    {p}:atLocation {p}:Carried").unwrap();
        }
        if let Some(d) = &it.unlocks_door {
            validate_local_ident(d, "item unlocks_door")?;
            write!(ttl, " ;\n    {p}:unlocksDoor {p}:{d}").unwrap();
        }
        if let Some(w) = &it.combines_with {
            validate_local_ident(w, "item combines_with")?;
            write!(ttl, " ;\n    {p}:combinesWith {p}:{w}").unwrap();
        }
        if let Some(into) = &it.combines_into {
            validate_local_ident(into, "item combines_into")?;
            write!(ttl, " ;\n    {p}:combinesInto {p}:{into}").unwrap();
        }
        emit_props_and_stocks(ttl, p, &it.properties, &it.stocks, prop_units, dims)?;
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_clues(
    ttl: &mut String,
    p: &str,
    items: &[NarrativeClueSpec],
    by_type: &mut BTreeMap<String, Vec<String>>,
) -> SpiResult<()> {
    for c in items {
        validate_local_ident(&c.id, "clue")?;
        validate_local_ident(&c.kind, "clue kind")?;
        Truth4::from_code(&c.world_truth)?;
        record_type(by_type, "Clue", &c.id);
        let mut types = vec![format!("{p}:Clue"), "cog:Claim".into()];
        if c.kind != "Clue" {
            types.push(format!("{p}:{}", c.kind));
            record_type(by_type, &c.kind, &c.id);
        }
        write!(
            ttl,
            "{p}:{} a {} ;\n    {p}:clueKind \"{}\" ;\n    cog:worldTruth \"{}\"",
            c.id,
            types.join(", "),
            c.kind,
            c.world_truth
        )
        .unwrap();
        for about in &c.about {
            validate_local_ident(about, "clue about")?;
            write!(ttl, " ;\n    cog:about {p}:{about}").unwrap();
        }
        if let Some(loc) = &c.location {
            validate_local_ident(loc, "clue location")?;
            let disc = c
                .discoverable_truth
                .as_deref()
                .unwrap_or(c.world_truth.as_str());
            Truth4::from_code(disc)?;
            write!(
                ttl,
                " ;\n    {p}:atLocation {p}:{loc} ;\n    {p}:discoverableTruth \"{disc}\""
            )
            .unwrap();
        }
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_clue_assertions(
    ttl: &mut String,
    p: &str,
    clues: &[NarrativeClueSpec],
) -> SpiResult<()> {
    let mut seq = 0usize;
    for cl in clues {
        for a in &cl.assertions {
            seq += 1;
            EpistemicKind::parse_kind(&a.kind)?;
            Truth4::from_code(&a.truth)?;
            writeln!(
                ttl,
                "{p}:Ep_{seq}_{} a cog:Assertion ;\n    cog:holder {p}:{} ;\n    cog:kind \"{}\" ;\n    cog:claim {p}:{} ;\n    cog:truth \"{}\" .",
                a.holder, a.holder, a.kind, cl.id, a.truth
            )
            .unwrap();
        }
    }
    Ok(())
}

pub(crate) fn emit_timer_entity(
    ttl: &mut String,
    p: &str,
    t: &NarrativeTimerSpec,
    by_type: &mut BTreeMap<String, Vec<String>>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    validate_local_ident(&t.id, "timer")?;
    let prop = t.property.as_deref().unwrap_or("remaining");
    validate_local_ident(prop, "timer property")?;
    if !t.initial.is_finite() || !t.rate.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "timer '{}' initial/rate must be finite",
            t.id
        )));
    }
    record_type(by_type, "Timer", &t.id);
    record_unit(prop, &t.unit, prop_units, dims)?;
    let armed_val = if t.armed.unwrap_or(true) { 1.0 } else { 0.0 };
    write!(
        ttl,
        "{p}:{} a {p}:Timer, {p}:Timer_{} ;\n    {p}:{prop} \"{}\"^^xsd:double ;\n    {p}:armed \"{}\"^^xsd:double",
        t.id,
        t.id,
        fmt_double(t.initial),
        fmt_double(armed_val)
    )
    .unwrap();
    if let Some(loc) = &t.location {
        validate_local_ident(loc, "timer location")?;
        write!(ttl, " ;\n    {p}:atLocation {p}:{loc}").unwrap();
    }
    writeln!(ttl, " .").unwrap();
    Ok(())
}

pub(crate) fn compile_timer_mechanisms(
    p: &str,
    time_unit: &str,
    t: &NarrativeTimerSpec,
) -> SpiResult<(FlowTemplate, ThresholdRule)> {
    let prop = t.property.as_deref().unwrap_or("remaining");
    let trigger_at = t.trigger_at.unwrap_or(0.0);
    if !trigger_at.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "timer '{}' trigger_at must be finite",
            t.id
        )));
    }
    let dir_str = t.direction.as_deref().unwrap_or("down_inclusive");
    let (direction, cmp) = match dir_str {
        "down_inclusive" => (CrossingDirection::DownInclusive, "<="),
        "up_inclusive" => (CrossingDirection::UpInclusive, ">="),
        other => {
            return Err(SpiError::ParseError(format!(
                "unsupported timer direction '{other}'"
            )));
        }
    };
    let rate_unit = format!("{}/{}", t.unit, time_unit);
    let rate_expr = t.rate_expression.clone().unwrap_or_else(|| {
        format!(
            "if_else(step(timer.armed - 0.5) >= 0.5, {}[{rate_unit}], 0.0[{rate_unit}])",
            fmt_double(t.rate)
        )
    });
    let match_type = format!("{p}:Timer_{}", t.id);
    let endpoint = Some(FlowEndpoint {
        target: "timer".into(),
        stock: format!("{p}:{prop}"),
    });
    let (outflow, inflow) = match direction {
        CrossingDirection::DownInclusive => (endpoint, None),
        CrossingDirection::UpInclusive => (None, endpoint),
    };
    let flow = FlowTemplate {
        id: format!("TimerFlow_{}", t.id),
        description: format!("Auto-compiled flow for timer {}", t.id),
        match_spec: FlowMatch {
            entity_type: match_type.clone(),
            var: Some("timer".into()),
            required_status: None,
            bindings: BTreeMap::new(),
            ..FlowMatch::default()
        },
        active_when: t.active_when.clone(),
        rate_expression: rate_expr,
        rate_unit,
        outflow,
        inflow,
        ..FlowTemplate::default()
    };
    let threshold = ThresholdRule {
        id: format!("TimerThreshold_{}", t.id),
        match_type,
        condition: format!("timer.{prop} {cmp} {}[{}]", fmt_double(trigger_at), t.unit),
        direction,
        emit_event: t.emit_event.clone(),
        graph_effects: t.on_trigger.clone(),
    };
    Ok((flow, threshold))
}

pub(crate) fn emit_extra_stocks(
    ttl: &mut String,
    p: &str,
    stocks: &BTreeMap<String, DraftStockSpec>,
    known: &BTreeSet<String>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    let mut grouped: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    for (k, spec) in stocks {
        let (ent, prop) = k.split_once('.').ok_or_else(|| {
            SpiError::ParseError(format!("stock key '{k}' must follow Entity.property"))
        })?;
        validate_local_ident(ent, "stock entity")?;
        validate_local_ident(prop, "stock property")?;
        if !spec.value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "stock '{k}' must be finite"
            )));
        }
        record_unit(prop, &spec.unit, prop_units, dims)?;
        grouped
            .entry(ent.to_string())
            .or_default()
            .insert(prop.to_string(), spec.value);
    }
    for (ent, props) in grouped {
        if !known.contains(&ent) {
            write!(ttl, "{p}:{ent} a {p}:Entity").unwrap();
        } else {
            write!(ttl, "{p}:{ent} ").unwrap();
        }
        for (idx, (prop, val)) in props.iter().enumerate() {
            let sep = if known.contains(&ent) && idx == 0 {
                ""
            } else {
                " ;\n    "
            };
            write!(ttl, "{sep}{p}:{prop} \"{}\"^^xsd:double", fmt_double(*val)).unwrap();
        }
        writeln!(ttl, " .").unwrap();
    }
    Ok(())
}

pub(crate) fn emit_props_and_stocks(
    ttl: &mut String,
    p: &str,
    props: &BTreeMap<String, String>,
    stocks: &BTreeMap<String, DraftStockSpec>,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    for (pred, val) in props {
        validate_local_ident(pred, "property")?;
        let obj = if val.contains(':') || val.starts_with('"') {
            val.clone()
        } else if val
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            && !val.is_empty()
        {
            format!("{p}:{val}")
        } else {
            format!("\"{}\"", val.replace('"', "\\\""))
        };
        write!(ttl, " ;\n    {p}:{pred} {obj}").unwrap();
    }
    for (prop, spec) in stocks {
        validate_local_ident(prop, "stock property")?;
        if !spec.value.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "stock '{prop}' must be finite"
            )));
        }
        record_unit(prop, &spec.unit, prop_units, dims)?;
        write!(
            ttl,
            " ;\n    {p}:{prop} \"{}\"^^xsd:double",
            fmt_double(spec.value)
        )
        .unwrap();
    }
    Ok(())
}

fn record_unit(
    prop: &str,
    unit: &str,
    prop_units: &mut BTreeMap<String, String>,
    dims: &mut BTreeSet<String>,
) -> SpiResult<()> {
    validate_dim_atom(unit, dims)?;
    if let Some(prev) = prop_units.get(prop) {
        if prev != unit {
            return Err(SpiError::UnitMismatch {
                expected: prev.clone(),
                actual: unit.to_string(),
                context: format!("property '{prop}' unit mismatch"),
            });
        }
    } else {
        prop_units.insert(prop.to_string(), unit.to_string());
    }
    Ok(())
}

pub(crate) fn validate_dim_atom(expr: &str, dims: &mut BTreeSet<String>) -> SpiResult<()> {
    let _ = DimensionVector::parse(expr)?;
    for tok in expr.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-') {
        if !tok.is_empty() && !tok.chars().all(|c| c.is_ascii_digit()) {
            dims.insert(tok.to_string());
        }
    }
    Ok(())
}

pub(crate) fn record_type(by_type: &mut BTreeMap<String, Vec<String>>, ty: &str, id: &str) {
    by_type
        .entry(ty.to_string())
        .or_default()
        .push(id.to_string());
}
