use crate::eval::{check_precondition, lookup_fact_value, split_top_cmp};
use crate::grounder_effects::{apply_effect, resolve_entity_pred};
use crate::lo_epistemic_op::extract_inline_meta_bindings;
use crate::observability::ObservabilityIndex;
use crate::view::{build_omniscient_physical_view, compute_event_observers, local_name};
use rena_rdf::term::{NamedNode, Term};
use rena_world_spi::{
    allocate_unique_event_id, ActionArgValue, ActionInvocation, ActionSchema, ActorView,
    CommittedEvent, EventVisibility, GateUpdate, GroundedAction, ObservabilityLevel, PrefixMap,
    SpiError, SpiResult, Truth4, WorldDelta, WorldView, WriteGate, WriteGateKey, WriteGateMode,
    COG_NS, RDF_TYPE, SYS_URN_PREFIX,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn ground_actions_impl(
    actor_view: &ActorView,
    schemas: &[ActionSchema],
) -> SpiResult<Vec<GroundedAction>> {
    let mut grounded = Vec::new();
    for schema in schemas {
        let param_units: BTreeMap<String, Option<String>> = schema
            .parameters
            .iter()
            .map(|p| (p.name.clone(), p.unit.clone()))
            .collect();
        for args in enumerate_param_assignments(actor_view, schema)? {
            if schema.preconditions.iter().all(|pre| {
                check_precondition(actor_view, &args, &param_units, pre).unwrap_or(false)
            }) {
                grounded.push(GroundedAction {
                    schema_id: schema.id.clone(),
                    args,
                });
            }
        }
    }
    Ok(grounded)
}

pub(crate) fn apply_action_impl(
    actor_view: &ActorView,
    invocation: &ActionInvocation,
    schemas: &[ActionSchema],
) -> SpiResult<WorldDelta> {
    let schema = find_schema(invocation, schemas)?;
    let param_units = param_units_map(schema);
    for pre in &schema.preconditions {
        if !check_precondition(actor_view, &invocation.args, &param_units, pre)? {
            return Err(SpiError::PreconditionFailed(format!(
                "action '{}' blocked by precondition '{}'",
                schema.id, pre
            )));
        }
    }
    let mut delta = WorldDelta {
        world_id: actor_view.world_id.clone(),
        branch_id: actor_view.branch_id.clone(),
        ..WorldDelta::default()
    };
    let cur_time = f64::from_bits(actor_view.current_time_bits);
    let mut written = Vec::new();
    for effect in &schema.effects {
        apply_effect(
            actor_view,
            actor_view,
            &invocation.args,
            cur_time,
            &mut delta,
            effect,
            &mut written,
        )?;
    }
    let empty_ids = BTreeSet::new();
    delta.events.push(build_committed_event(
        schema,
        invocation,
        &actor_view.prefixes,
        actor_view.current_time_bits,
        &empty_ids,
    ));
    Ok(delta)
}

/// Dual-track action application: cognitive guards & static `Private` rules run on `actor_view`;
/// objective physical preconditions (`U1` unlock) & old-value deletions run on omniscient `world_view`.
pub(crate) fn apply_action_in_world_impl(
    world_view: &dyn WorldView,
    actor_view: &ActorView,
    invocation: &ActionInvocation,
    schemas: &[ActionSchema],
) -> SpiResult<WorldDelta> {
    let schema = find_schema(invocation, schemas)?;
    let param_units = param_units_map(schema);
    let (omni_view, subj_types) = build_omniscient_physical_view(world_view, actor_view);
    let obs_idx = ObservabilityIndex::from_view(world_view);
    let mut u1_reads: BTreeSet<(String, String)> = BTreeSet::new();

    for (idx, pre) in schema.preconditions.iter().enumerate() {
        let is_cog = is_cognitive_precondition(pre);
        let refs = collect_arg_field_refs(pre, &invocation.args, &omni_view);
        let refs_private = refs.iter().any(|(ent, pred)| {
            obs_idx.level_for(subj_types.get(ent), pred) == Some(ObservabilityLevel::Private)
        });
        if refs_private
            && refs
                .iter()
                .filter(|(e, p)| {
                    obs_idx.level_for(subj_types.get(e), p) == Some(ObservabilityLevel::Private)
                })
                .any(|(e, p)| lookup_fact_value(actor_view, e, p).is_none())
        {
            return Err(sanitized_pre_err(&schema.id, idx));
        }
        let eval_view = if is_cog || refs_private {
            actor_view
        } else {
            &omni_view
        };
        let ok = match check_precondition(eval_view, &invocation.args, &param_units, pre) {
            Ok(b) => b,
            Err(SpiError::UnknownProperty(_) | SpiError::PreconditionFailed(_)) => {
                return Err(sanitized_pre_err(&schema.id, idx));
            }
            Err(e) => return Err(e),
        };
        if !ok {
            return Err(sanitized_pre_err(&schema.id, idx));
        }
        if !is_cog && !refs_private {
            u1_reads.extend(refs);
        }
    }

    let mut delta = WorldDelta {
        world_id: actor_view.world_id.clone(),
        branch_id: actor_view.branch_id.clone(),
        ..WorldDelta::default()
    };
    let cur_time = f64::from_bits(actor_view.current_time_bits);
    let mut written_triples = Vec::new();
    for effect in &schema.effects {
        apply_effect(
            &omni_view,
            actor_view,
            &invocation.args,
            cur_time,
            &mut delta,
            effect,
            &mut written_triples,
        )?;
    }

    let existing_event_ids: BTreeSet<String> = world_view
        .events()
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    let event = build_committed_event(
        schema,
        invocation,
        &actor_view.prefixes,
        actor_view.current_time_bits,
        &existing_event_ids,
    );
    let o_step = compute_step_observers(world_view, invocation, &event);

    for (s, p, o) in written_triples {
        if is_skip_gate_triple(&s, &p, &o) {
            continue;
        }
        match &event.visibility {
            EventVisibility::Covert => delta.gate_updates.push(GateUpdate::Set(WriteGate {
                subject: s,
                predicate: p,
                object: o,
                mode: WriteGateMode::Covert,
                observers: o_step.clone(),
            })),
            EventVisibility::Witnesses(_) => delta.gate_updates.push(GateUpdate::Set(WriteGate {
                subject: s,
                predicate: p,
                object: o,
                mode: WriteGateMode::Witnesses,
                observers: o_step.clone(),
            })),
            EventVisibility::PublicByExposure => {
                delta.gate_updates.push(GateUpdate::Clear((s, p, o)))
            }
        }
    }

    if !u1_reads.is_empty() {
        let deleted: BTreeSet<WriteGateKey> = delta
            .quad_deletes
            .iter()
            .map(|q| (q.s.clone(), q.p.clone(), q.o.clone()))
            .collect();
        for q in world_view.state_quads() {
            if is_skip_gate_triple(&q.s, &q.p, &q.o) {
                continue;
            }
            if let Term::NamedNode(ref sn) = q.s {
                let k = (q.s.clone(), q.p.clone(), q.o.clone());
                if !deleted.contains(&k) && u1_reads.contains(&(sn.0.clone(), q.p.0.clone())) {
                    delta.gate_updates.push(GateUpdate::UnionObservers {
                        key: k,
                        observers: o_step.clone(),
                    });
                }
            }
        }
    }

    delta.events.push(event);
    Ok(delta)
}

fn find_schema<'a>(
    inv: &ActionInvocation,
    schemas: &'a [ActionSchema],
) -> SpiResult<&'a ActionSchema> {
    schemas
        .iter()
        .find(|s| s.id == inv.schema_id)
        .ok_or_else(|| SpiError::NotFound(format!("unknown action schema '{}'", inv.schema_id)))
}

fn param_units_map(schema: &ActionSchema) -> BTreeMap<String, Option<String>> {
    schema
        .parameters
        .iter()
        .map(|p| (p.name.clone(), p.unit.clone()))
        .collect()
}

fn sanitized_pre_err(schema_id: &str, idx: usize) -> SpiError {
    SpiError::PreconditionFailed(format!(
        "action '{schema_id}' blocked by unsatisfied precondition #{}",
        idx + 1
    ))
}

fn build_committed_event(
    schema: &ActionSchema,
    invocation: &ActionInvocation,
    prefixes: &PrefixMap,
    time_bits: u64,
    existing_event_ids: &BTreeSet<String>,
) -> CommittedEvent {
    let cur_time = f64::from_bits(time_bits);
    let primary_target = invocation
        .args
        .values()
        .find_map(|v| v.as_symbol().map(|s| prefixes.expand(s)))
        .unwrap_or_else(|| prefixes.expand(&invocation.actor));
    let base_id = format!("act:{}:{time_bits}", schema.id);
    let event_id = allocate_unique_event_id(&base_id, existing_event_ids);
    CommittedEvent {
        event_id,
        kind: format!("action:{}", schema.id),
        time: cur_time,
        target_entity: primary_target,
        cause_ref: Some(prefixes.expand(&invocation.actor)),
        summary: format!("Executed {} at t={cur_time}", schema.id),
        head_digest: String::new(),
        visibility: resolve_event_visibility(&schema.visibility, invocation, prefixes),
        reveal_cursor: None,
    }
}

fn is_skip_gate_triple(s: &Term, p: &NamedNode, o: &Term) -> bool {
    let is_sys = |t: &Term| matches!(t, Term::NamedNode(n) if n.0.starts_with(SYS_URN_PREFIX));
    is_sys(s)
        || is_sys(o)
        || p.0.starts_with(SYS_URN_PREFIX)
        || p.0.starts_with(COG_NS)
        || p.0 == RDF_TYPE
}

fn is_cognitive_precondition(pre: &str) -> bool {
    let t = pre.trim();
    t.starts_with("actor_knows_location_or_weakness(")
        || t.starts_with("actor_knows_about(")
        || t.starts_with("sender_has_cognition(")
        || t.starts_with("actor_holds_claim(")
}

fn collect_arg_field_refs(
    pre: &str,
    args: &BTreeMap<String, ActionArgValue>,
    omni_view: &ActorView,
) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    let bytes = pre.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &pre[start..i];
            if i < bytes.len() && bytes[i] == b'.' && args.contains_key(ident) {
                let preceded_bad = start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric()
                        || matches!(bytes[start - 1], b'_' | b':'));
                if !preceded_bad
                    && i + 1 < bytes.len()
                    && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
                {
                    let p_start = i + 1;
                    i = p_start;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    let prop = &pre[p_start..i];
                    if let Some(sym) = args.get(ident).and_then(|v| v.as_symbol()) {
                        let ent = omni_view.prefixes.expand(sym);
                        let pred = resolve_entity_pred(omni_view, &ent, prop);
                        out.insert((ent, pred));
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn compute_step_observers(
    world_view: &dyn WorldView,
    invocation: &ActionInvocation,
    event: &CommittedEvent,
) -> BTreeSet<String> {
    let prefixes = world_view.prefixes();
    let actor_iri = prefixes.expand(&invocation.actor);
    let mut o_step = compute_event_observers(world_view, event);
    o_step.insert(actor_iri.clone());
    match &event.visibility {
        EventVisibility::Covert => {
            o_step = BTreeSet::from([actor_iri]);
        }
        EventVisibility::Witnesses(w) => {
            o_step = BTreeSet::from([actor_iri]);
            for x in w {
                o_step.insert(prefixes.expand(x));
            }
        }
        EventVisibility::PublicByExposure => {
            let mut arg_entities: BTreeSet<String> = BTreeSet::from([actor_iri.clone()]);
            for v in invocation.args.values() {
                if let Some(s) = v.as_symbol() {
                    arg_entities.insert(prefixes.expand(s));
                }
            }
            let state_quads = world_view.state_quads();
            let meta_bindings =
                extract_inline_meta_bindings(&state_quads, &world_view.schema_quads());
            let mut loc_iris: BTreeSet<String> = BTreeSet::new();
            for q in &state_quads {
                if meta_bindings.copresence_props.contains(&q.p.0) {
                    if let (Term::NamedNode(sn), Term::NamedNode(on)) = (&q.s, &q.o) {
                        if arg_entities.contains(&sn.0) {
                            loc_iris.insert(on.0.clone());
                        }
                    }
                }
            }
            for ent in arg_entities.into_iter().chain(loc_iris) {
                let mut ev_copy = event.clone();
                ev_copy.target_entity = ent;
                o_step.extend(compute_event_observers(world_view, &ev_copy));
            }
        }
    }
    o_step
}

fn resolve_event_visibility(
    vis: &EventVisibility,
    invocation: &ActionInvocation,
    prefixes: &PrefixMap,
) -> EventVisibility {
    match vis {
        EventVisibility::PublicByExposure => EventVisibility::PublicByExposure,
        EventVisibility::Covert => EventVisibility::Covert,
        EventVisibility::Witnesses(raw) => {
            let mut resolved = BTreeSet::new();
            for entry in raw {
                if let Some(param) = entry.strip_prefix('?') {
                    if let Some(sym) = invocation.args.get(param).and_then(|v| v.as_symbol()) {
                        resolved.insert(prefixes.expand(sym));
                    } else if param == "actor" {
                        resolved.insert(prefixes.expand(&invocation.actor));
                    }
                } else {
                    resolved.insert(prefixes.expand(entry));
                }
            }
            EventVisibility::Witnesses(resolved)
        }
    }
}

fn extract_precondition_bounds(param_name: &str, preconditions: &[String]) -> Vec<f64> {
    let mut vals = Vec::new();
    for pre in preconditions {
        let Some(((lhs, _), rhs)) = split_top_cmp(pre.trim()) else {
            continue;
        };
        let (l, r) = (lhs.trim(), rhs.trim());
        let candidate = if l == param_name {
            Some(r)
        } else if r == param_name {
            Some(l)
        } else {
            None
        };
        if let Some(raw_num) = candidate {
            let num_part = raw_num.split('[').next().unwrap_or(raw_num).trim();
            if let Ok(v) = num_part.parse::<f64>() {
                if v.is_finite() {
                    vals.push(if v == 0.0 { 0.0 } else { v });
                }
            }
        }
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    vals.dedup_by(|a, b| (*a - *b).abs() <= 1e-12);
    vals
}

fn enumerate_param_assignments(
    view: &ActorView,
    schema: &ActionSchema,
) -> SpiResult<Vec<BTreeMap<String, ActionArgValue>>> {
    let mut pools: Vec<(String, Vec<ActionArgValue>)> = Vec::with_capacity(schema.parameters.len());
    for p in &schema.parameters {
        let vals: Vec<ActionArgValue> = if matches!(p.param_type.as_str(), "double" | "xsd:double")
        {
            let nums = if let Some(dom) = &p.domain {
                dom.enumerate(64)?
            } else {
                let bounds = extract_precondition_bounds(&p.name, &schema.preconditions);
                if bounds.is_empty() {
                    vec![1.0]
                } else {
                    bounds
                }
            };
            nums.into_iter().map(ActionArgValue::Number).collect()
        } else if p.param_type == "Truth4" {
            vec![
                ActionArgValue::Truth(Truth4::True),
                ActionArgValue::Truth(Truth4::False),
            ]
        } else {
            find_entities_for_param(view, &p.param_type, &p.name, p.is_actor)
                .into_iter()
                .map(ActionArgValue::Symbol)
                .collect()
        };
        if vals.is_empty() {
            return Ok(Vec::new());
        }
        pools.push((p.name.clone(), vals));
    }
    let mut acc = vec![BTreeMap::new()];
    for (name, vals) in pools {
        let mut next = Vec::new();
        for existing in &acc {
            for v in &vals {
                let mut m = existing.clone();
                m.insert(name.clone(), v.clone());
                next.push(m);
            }
        }
        acc = next;
    }
    Ok(acc)
}

fn find_entities_for_param(
    view: &ActorView,
    param_type: &str,
    param_name: &str,
    param_is_actor: bool,
) -> Vec<String> {
    const RDFS_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
    const RDFS_SUBPROP_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
    let want_iri = view.prefixes.expand(param_type);
    let want_local = local_name(param_type);
    let mut membership_props = BTreeSet::from([rena_lo_spi::RMETA_MEMBERSHIP.to_string()]);
    let mut sub_classes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (s, p, o) in &view.visible_facts {
        if p == RDFS_SUBPROP_OF && o.as_str() == rena_lo_spi::RMETA_MEMBERSHIP {
            membership_props.insert(s.clone());
        } else if p == RDFS_SUBCLASS_OF {
            sub_classes
                .entry(o.as_str().to_string())
                .or_default()
                .push(s.clone());
        }
    }
    let mut allowed_classes = BTreeSet::from([want_iri.clone()]);
    for parent in sub_classes.keys() {
        if local_name(parent) == want_local {
            allowed_classes.insert(parent.clone());
        }
    }
    if param_is_actor {
        allowed_classes.insert(rena_lo_spi::RMETA_PERSPECTIVE.to_string());
    }
    let mut stack: Vec<String> = allowed_classes.iter().cloned().collect();
    while let Some(cur) = stack.pop() {
        if let Some(children) = sub_classes.get(&cur) {
            for child in children {
                if allowed_classes.insert(child.clone()) {
                    stack.push(child.clone());
                }
            }
        }
    }
    let mut set = BTreeSet::new();
    for (s, p, o) in &view.visible_facts {
        if p == RDF_TYPE
            && (allowed_classes.contains(o.as_str()) || local_name(o.as_str()) == want_local)
        {
            set.insert(s.clone());
        }
    }
    if param_is_actor || param_name == "actor" || param_name == "sender" {
        set.insert(view.actor.clone());
        let filtered: Vec<String> = set
            .iter()
            .filter(|cand| {
                *cand == &view.actor
                    || view.visible_facts.iter().any(|(s, p, o)| {
                        s == &view.actor
                            && membership_props.contains(p)
                            && o.as_str() == cand.as_str()
                    })
            })
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    set.into_iter().collect()
}
