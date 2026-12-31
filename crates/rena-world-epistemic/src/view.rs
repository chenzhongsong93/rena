use crate::lo_epistemic_op::{evaluate_hub_guard, extract_inline_meta_bindings, HubGuardDecision};
use crate::observability::ObservabilityIndex;
use crate::view_helpers::{
    is_cognition_meta_pred, is_world_retracted, is_world_truth_pred, parse_rmeta_truth4,
};
use rena_lo_spi::{Truth4 as LoTruth4, RMETA_BELIEF, RMETA_HOLDER, RMETA_WORLD_TRUTH};
use rena_rdf::term::{NamedNode, Term};
use rena_world_spi::{
    ActorId, ActorView, BranchReplayLog, CognitionAssertion, CognitionDelta, CommittedEvent,
    ConditionExpr, EpistemicEngine, EpistemicKind, EventVisibility, FactValue, ObservabilityLevel,
    PluginKind, PluginManifest, ReaderView, RenaPlugin, SpiResult, Truth4, WorldView, WriteGate,
    WriteGateKey, COG_ABOUT, COG_ABOUT_PREDICATE, COG_ASSERTION, COG_CANNOT_OBSERVE,
    COG_OBSERVABILITY, COG_OBSERVABLE_BY, COG_VISIBILITY, COG_VISIBLE_TO, PLUGIN_CONTRACT_V1,
    RDF_REIFIES, RDF_TYPE,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Non-interfering Belnap four-valued epistemic engine implementing SPI `EpistemicEngine`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultEpistemicEngine;

impl RenaPlugin for DefaultEpistemicEngine {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.epistemic.truth4".into(),
            group: "epistemic".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Belnap four-valued epistemic engine with strict non-interfering actor views"
                .into(),
            capabilities: vec![
                "epistemic-engine".into(),
                "truth4".into(),
                "non-interference".into(),
            ],
            dependencies: Vec::new(),
        }
    }
}

impl EpistemicEngine for DefaultEpistemicEngine {
    fn project_view(&self, view: &dyn WorldView, actor: &ActorId) -> SpiResult<ActorView> {
        let prefixes = view.prefixes().clone();
        let actor_iri = prefixes.expand(actor);
        let obs_index = ObservabilityIndex::from_view(view);
        let obs_is_empty = obs_index.is_empty();
        let write_gates = view.write_gates();
        let gate_map: HashMap<WriteGateKey, &WriteGate> = if write_gates.is_empty() {
            HashMap::new()
        } else {
            write_gates
                .iter()
                .map(|wg| {
                    (
                        (wg.subject.clone(), wg.predicate.clone(), wg.object.clone()),
                        wg,
                    )
                })
                .collect()
        };

        let all_quads = view.state_quads();
        let meta_bindings = extract_inline_meta_bindings(&all_quads, &view.schema_quads());
        let mut group_members: HashSet<String> = HashSet::new();
        let mut actor_groups: HashSet<String> = HashSet::new();
        let mut sensitive_type_subjects: HashSet<String> = HashSet::new();
        let mut subject_types: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut subject_visibility: HashMap<String, String> = HashMap::new();
        let mut subject_visible_to: HashMap<String, HashSet<String>> = HashMap::new();
        let mut subject_owners: HashMap<String, HashSet<String>> = HashMap::new();
        let mut copresence_hub_members: HashMap<(String, String), HashSet<String>> = HashMap::new();
        let mut membership_hub_members: HashMap<(String, String), HashSet<String>> = HashMap::new();
        let mut actor_location_edges: HashSet<(String, String)> = HashSet::new();
        let mut subject_location_edges: HashMap<String, HashSet<(String, String)>> = HashMap::new();
        let mut actor_group_edges: HashSet<(String, String)> = HashSet::new();
        let mut rmeta_belief_nodes: HashSet<String> = HashSet::new();
        let mut rmeta_belief_holder: HashMap<String, String> = HashMap::new();
        let mut rmeta_world_truth_reifiers: HashSet<String> = HashSet::new();
        let mut triple_world_truths: HashMap<(Term, NamedNode, Term), LoTruth4> = HashMap::new();
        let mut reifier_wt_vals: HashMap<String, LoTruth4> = HashMap::new();
        let mut reifier_targets: HashMap<String, (Term, NamedNode, Term)> = HashMap::new();
        let mut claim_abouts: HashMap<String, Vec<String>> = HashMap::new();
        let mut claim_about_preds: HashMap<String, Vec<String>> = HashMap::new();
        let quad_count = all_quads.len();

        for q in &all_quads {
            if is_sys_quad(q) || is_world_truth_pred(&q.p.0) {
                if is_world_truth_pred(&q.p.0) {
                    if let Some(t4) = parse_rmeta_truth4(&q.o) {
                        if let Term::Triple(tt) = &q.s {
                            let key = (tt.s().clone(), tt.p.clone(), tt.o().clone());
                            triple_world_truths
                                .entry(key)
                                .and_modify(|cur| *cur = cur.join(t4))
                                .or_insert(t4);
                        } else {
                            let key = term_str_cow(&q.s).into_owned();
                            rmeta_world_truth_reifiers.insert(key.clone());
                            reifier_wt_vals
                                .entry(key)
                                .and_modify(|cur| *cur = cur.join(t4))
                                .or_insert(t4);
                        }
                    } else if q.p.0 == RMETA_WORLD_TRUTH && !matches!(q.s, Term::Triple(_)) {
                        rmeta_world_truth_reifiers.insert(term_str_cow(&q.s).into_owned());
                    }
                }
                continue;
            }
            let s_cow = term_str_cow(&q.s);
            let s_str = s_cow.as_ref();

            if q.p.0 == RDF_REIFIES {
                if let Term::Triple(tt) = &q.o {
                    reifier_targets.insert(
                        s_str.to_owned(),
                        (tt.s().clone(), tt.p.clone(), tt.o().clone()),
                    );
                }
            } else if q.p.0 == RDF_TYPE {
                let o_exp = expand_term_cow(&prefixes, &q.o);
                if o_exp.as_ref() == COG_ASSERTION {
                    continue;
                }
                if o_exp.as_ref() == RMETA_BELIEF {
                    rmeta_belief_nodes.insert(s_str.to_owned());
                }
                subject_types
                    .entry(s_str.to_owned())
                    .or_default()
                    .insert(o_exp.as_ref().to_owned());
                if is_sensitive_token_ascii(local_name(o_exp.as_ref())) {
                    sensitive_type_subjects.insert(s_str.to_owned());
                }
            } else if q.p.0 == RMETA_HOLDER {
                let o_exp = expand_term_cow(&prefixes, &q.o);
                rmeta_belief_holder.insert(s_str.to_owned(), o_exp.into_owned());
            } else if q.p.0 == COG_VISIBILITY {
                let o_exp = expand_term_cow(&prefixes, &q.o);
                subject_visibility.insert(
                    s_str.to_owned(),
                    local_name(o_exp.as_ref()).to_ascii_lowercase(),
                );
            } else if q.p.0 == COG_VISIBLE_TO {
                let o_exp = expand_term_cow(&prefixes, &q.o);
                subject_visible_to
                    .entry(s_str.to_owned())
                    .or_default()
                    .insert(o_exp.into_owned());
            } else if q.p.0 == COG_ABOUT {
                let o_exp = expand_term_cow(&prefixes, &q.o);
                claim_abouts
                    .entry(s_str.to_owned())
                    .or_default()
                    .push(o_exp.into_owned());
            } else if q.p.0 == COG_ABOUT_PREDICATE {
                let o_exp = expand_term_cow(&prefixes, &q.o);
                claim_about_preds
                    .entry(s_str.to_owned())
                    .or_default()
                    .push(o_exp.into_owned());
            } else if meta_bindings.membership_props.contains(&q.p.0) {
                let o_exp = expand_term_cow(&prefixes, &q.o).into_owned();
                let hub_key = (o_exp.clone(), q.p.0.clone());
                membership_hub_members
                    .entry(hub_key.clone())
                    .or_default()
                    .insert(s_str.to_owned());
                if o_exp == actor_iri {
                    group_members.insert(s_str.to_owned());
                }
                if s_str == actor_iri {
                    actor_group_edges.insert(hub_key);
                }
                subject_owners
                    .entry(s_str.to_owned())
                    .or_default()
                    .insert(o_exp);
            } else if meta_bindings.copresence_props.contains(&q.p.0) {
                let o_exp = expand_term_cow(&prefixes, &q.o).into_owned();
                let hub_key = (o_exp, q.p.0.clone());
                copresence_hub_members
                    .entry(hub_key.clone())
                    .or_default()
                    .insert(s_str.to_owned());
                if s_str == actor_iri {
                    actor_location_edges.insert(hub_key.clone());
                }
                subject_location_edges
                    .entry(s_str.to_owned())
                    .or_default()
                    .insert(hub_key);
            }
        }

        // 仅允许通过 rmeta:bridgeable 与 rmeta:maxFanout 护栏的 2 跳枢纽传递同场/组织曝光
        let hub_allows = |hub_iri: &str, members: Option<&HashSet<String>>| -> bool {
            let fanout = members.map_or(0, HashSet::len);
            let types: Vec<String> = subject_types
                .get(hub_iri)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            matches!(
                evaluate_hub_guard(&meta_bindings, hub_iri, &types, fanout),
                HubGuardDecision::Allow
            )
        };
        for (hub_iri, prop_iri) in &actor_group_edges {
            if hub_allows(
                hub_iri,
                membership_hub_members.get(&(hub_iri.clone(), prop_iri.clone())),
            ) {
                actor_groups.insert(hub_iri.clone());
            }
        }
        let allowed_actor_locations: HashSet<(String, String)> = actor_location_edges
            .into_iter()
            .filter(|k| hub_allows(&k.0, copresence_hub_members.get(k)))
            .collect();

        let mut assertions = view.cognition_for(&actor_iri);
        for member in &group_members {
            assertions.extend(view.cognition_for(member));
        }
        assertions.sort();
        assertions.dedup();
        let claim_truths = aggregate_claim_truths_ref(&assertions);

        // Only Truth4::True or Truth4::Conflict unlocks claims/targets (`WP-P2-2a` fix for Truth4::False).
        let mut unlocked_subjects: HashSet<String> = HashSet::new();
        let mut unlocked_subject_preds: HashSet<(String, String)> = HashSet::new();
        for (claim_iri, truth) in &claim_truths {
            if !matches!(truth, Truth4::True | Truth4::Conflict) {
                continue;
            }
            let claim_exp = prefixes.expand(claim_iri);
            unlocked_subjects.insert(claim_exp.clone());
            if let Some(targets) = claim_abouts.get(&claim_exp) {
                let preds = claim_about_preds.get(&claim_exp);
                for tgt in targets {
                    match preds {
                        Some(ps) if !ps.is_empty() => {
                            for pr in ps {
                                unlocked_subject_preds.insert((tgt.clone(), pr.clone()));
                            }
                        }
                        _ => {
                            unlocked_subjects.insert(tgt.clone());
                        }
                    }
                }
            }
        }

        for (r_id, wt) in reifier_wt_vals {
            if let Some(triple_key) = reifier_targets.get(&r_id) {
                triple_world_truths
                    .entry(triple_key.clone())
                    .and_modify(|cur| *cur = cur.join(wt))
                    .or_insert(wt);
            }
        }

        let has_restrictions =
            !sensitive_type_subjects.is_empty() || !subject_visibility.is_empty();
        let has_gates = !gate_map.is_empty();
        let has_unlocked_subjects = !unlocked_subjects.is_empty();
        let has_unlocked_preds = !unlocked_subject_preds.is_empty();
        let is_explicitly_permitted = |s_str: &str| -> bool {
            s_str == actor_iri
                || (!subject_visible_to.is_empty()
                    && subject_visible_to.get(s_str).is_some_and(|set| {
                        set.contains(&actor_iri) || set.iter().any(|x| actor_groups.contains(x))
                    }))
                || (!subject_owners.is_empty()
                    && subject_owners.get(s_str).is_some_and(|set| {
                        set.contains(&actor_iri) || set.iter().any(|x| actor_groups.contains(x))
                    }))
        };
        let is_colocated = |s_str: &str| -> bool {
            !allowed_actor_locations.is_empty()
                && subject_location_edges
                    .get(s_str)
                    .is_some_and(|locs| locs.iter().any(|l| allowed_actor_locations.contains(l)))
        };

        let mut visible_facts = Vec::with_capacity(quad_count);
        view.visit_state_quads(&mut |q| {
            if is_sys_quad(q)
                || is_cognition_meta_pred(&q.p.0)
                || matches!(
                    q.p.0.as_str(),
                    COG_VISIBILITY
                        | COG_VISIBLE_TO
                        | COG_OBSERVABLE_BY
                        | COG_CANNOT_OBSERVE
                        | COG_OBSERVABILITY
                )
            {
                return;
            }
            if !triple_world_truths.is_empty()
                && is_world_retracted(triple_world_truths.get(&(
                    q.s.clone(),
                    q.p.clone(),
                    q.o.clone(),
                )))
            {
                return;
            }
            if q.p.0 == RDF_TYPE && term_str_cow(&q.o).as_ref() == COG_ASSERTION {
                return;
            }

            // Dynamic `:gates` protection (`missing` semantics for non-observers).
            if has_gates {
                let gkey = (q.s.clone(), q.p.clone(), q.o.clone());
                if let Some(gate) = gate_map.get(&gkey) {
                    let allowed = gate.observers.contains(&actor_iri)
                        || gate.observers.iter().any(|x| actor_groups.contains(x));
                    if !allowed {
                        return;
                    }
                }
            }

            let s_cow = term_str_cow(&q.s);
            let s_str = s_cow.as_ref();
            if rmeta_belief_nodes.contains(s_str) {
                if rmeta_belief_holder.get(s_str).map(String::as_str) != Some(actor_iri.as_str()) {
                    return;
                }
            } else if rmeta_world_truth_reifiers.contains(s_str) {
                return;
            }
            let unlocked_by_claim = (has_unlocked_subjects && unlocked_subjects.contains(s_str))
                || (has_unlocked_preds
                    && unlocked_subject_preds.contains(&(s_str.to_owned(), q.p.0.clone())));
            let static_lvl = if obs_is_empty {
                None
            } else {
                obs_index.level_for(subject_types.get(s_str), &q.p.0)
            };

            match static_lvl {
                Some(ObservabilityLevel::Private) => {
                    if !(is_explicitly_permitted(s_str) || unlocked_by_claim) {
                        return;
                    }
                }
                Some(ObservabilityLevel::Located) => {
                    if !(is_explicitly_permitted(s_str) || is_colocated(s_str) || unlocked_by_claim)
                    {
                        return;
                    }
                }
                Some(ObservabilityLevel::Public) | None => {}
            }

            let vis = if has_restrictions && !subject_visibility.is_empty() {
                subject_visibility.get(s_str).map(String::as_str)
            } else {
                None
            };
            if has_restrictions {
                match vis {
                    Some("private") | Some("secret") => {
                        if !(is_explicitly_permitted(s_str) || unlocked_by_claim) {
                            return;
                        }
                    }
                    Some("faction") => {
                        if !(is_explicitly_permitted(s_str)
                            || group_members.contains(s_str)
                            || actor_groups.contains(s_str)
                            || unlocked_by_claim)
                        {
                            return;
                        }
                    }
                    Some("colocated") => {
                        if !(is_explicitly_permitted(s_str)
                            || is_colocated(s_str)
                            || unlocked_by_claim)
                        {
                            return;
                        }
                    }
                    Some("public") => {}
                    _ => {
                        if !sensitive_type_subjects.is_empty()
                            && sensitive_type_subjects.contains(s_str)
                            && !(is_explicitly_permitted(s_str) || unlocked_by_claim)
                        {
                            return;
                        }
                    }
                }
            }

            let pred_local = local_name(&q.p.0);
            if is_sensitive_token_ascii(pred_local)
                && !(is_explicitly_permitted(s_str)
                    || matches!(vis, Some("public"))
                    || matches!(static_lvl, Some(ObservabilityLevel::Public))
                    || unlocked_by_claim)
            {
                return;
            }

            let o_val = FactValue::from_term(&q.o);
            visible_facts.push((s_cow.into_owned(), q.p.0.clone(), o_val));
        });
        if !visible_facts.windows(2).all(|w| w[0] < w[1]) {
            visible_facts.sort_unstable();
            visible_facts.dedup();
        }

        Ok(ActorView {
            world_id: view.world_id().clone(),
            branch_id: view.branch_id().clone(),
            actor: actor_iri,
            current_time_bits: view.current_time().to_bits(),
            prefixes,
            visible_facts,
            assertions,
            claim_truths,
        })
    }

    fn eval_truth4(&self, actor_view: &ActorView, expr: &ConditionExpr) -> SpiResult<Truth4> {
        eval_condition(actor_view, expr)
    }

    fn project_reader_view(
        &self,
        view: &dyn WorldView,
        log: &BranchReplayLog,
        reveal_cursor: u64,
        revealed_events: &BTreeSet<String>,
    ) -> SpiResult<ReaderView> {
        crate::reader_view::project_reader_view_impl(view, log, reveal_cursor, revealed_events)
    }

    fn propagate_observation(
        &self,
        view: &dyn WorldView,
        event: &CommittedEvent,
    ) -> SpiResult<Vec<CognitionDelta>> {
        let observers = compute_event_observers(view, event);
        let claim = event.kind.clone();
        Ok(observers
            .into_iter()
            .map(|actor| CognitionDelta {
                actor: actor.clone(),
                assertion: CognitionAssertion {
                    id: format!("urn:rena:cognition:obs:{}:{}", event.event_id, actor),
                    holder: actor,
                    kind: EpistemicKind::Observed,
                    claim: claim.clone(),
                    truth: Truth4::True,
                    source: Some(event.target_entity.clone()),
                    timestamp_key: Some(format!("{:.4}", event.time)),
                },
            })
            .collect())
    }
}

/// Computes the canonical event observer set `O_step` shared by observation propagation & `:gates`.
pub fn compute_event_observers(view: &dyn WorldView, event: &CommittedEvent) -> BTreeSet<String> {
    let prefixes = view.prefixes();
    let target_iri = prefixes.expand(&event.target_entity);
    let kind_iri = prefixes.expand(&event.kind);
    let mut colocated = BTreeSet::new();
    let mut observable_by = BTreeSet::new();
    let mut cannot_observe = BTreeSet::new();
    let mut known_actors = BTreeSet::new();
    let mut target_visibility: Option<String> = None;

    let all_quads = view.state_quads();
    let meta_bindings = extract_inline_meta_bindings(&all_quads, &view.schema_quads());
    let mut hub_types: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut hub_colocated: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for q in &all_quads {
        if is_sys_quad(q) {
            continue;
        }
        let s_str = term_str(&q.s);
        let o_exp = expand_term_cow(prefixes, &q.o);

        if q.p.0 == RDF_TYPE {
            hub_types
                .entry(s_str.clone())
                .or_default()
                .push(o_exp.as_ref().to_owned());
            if meta_bindings.perspective_classes.contains(o_exp.as_ref()) {
                known_actors.insert(s_str.clone());
            }
        }
        if meta_bindings.is_exposure_prop(&q.p.0) {
            known_actors.insert(s_str.clone());
            if o_exp.as_ref() == target_iri {
                hub_colocated
                    .entry(o_exp.as_ref().to_owned())
                    .or_default()
                    .insert(s_str.clone());
            }
        }
        if s_str == target_iri || s_str == kind_iri || s_str == event.event_id {
            if q.p.0 == COG_VISIBILITY {
                target_visibility = Some(local_name(o_exp.as_ref()).to_ascii_lowercase());
            } else if q.p.0 == COG_OBSERVABLE_BY {
                observable_by.insert(o_exp.as_ref().to_owned());
            } else if q.p.0 == COG_CANNOT_OBSERVE {
                cannot_observe.insert(o_exp.as_ref().to_owned());
            }
        }
        if q.p.0 == COG_CANNOT_OBSERVE
            && (o_exp.as_ref() == target_iri
                || o_exp.as_ref() == kind_iri
                || o_exp.as_ref() == event.event_id)
        {
            cannot_observe.insert(s_str);
        }
    }

    for (hub, members) in hub_colocated {
        let types = hub_types.get(&hub).map(Vec::as_slice).unwrap_or(&[]);
        if evaluate_hub_guard(&meta_bindings, &hub, types, members.len()) == HubGuardDecision::Allow
        {
            colocated.extend(members);
        }
    }

    match &event.visibility {
        EventVisibility::Covert => {
            let mut set = observable_by;
            if let Some(cause) = event.cause_ref.as_deref() {
                let actor_iri = prefixes.expand(cause);
                if known_actors.contains(&actor_iri) {
                    set.insert(actor_iri);
                }
            }
            set.into_iter()
                .filter(|a| !cannot_observe.contains(a))
                .collect()
        }
        EventVisibility::Witnesses(witnesses) => witnesses
            .iter()
            .map(|w| prefixes.expand(w))
            .filter(|a| !cannot_observe.contains(a))
            .collect(),
        EventVisibility::PublicByExposure => {
            let is_covert = is_sensitive_token_ascii(local_name(&event.kind))
                || event
                    .cause_ref
                    .as_deref()
                    .is_some_and(is_covert_cause_ascii)
                || target_visibility
                    .as_deref()
                    .is_some_and(|v| matches!(v, "private" | "secret"));
            if is_covert {
                observable_by
                    .into_iter()
                    .filter(|a| !cannot_observe.contains(a))
                    .collect()
            } else {
                colocated
                    .union(&observable_by)
                    .filter(|a| !cannot_observe.contains(*a))
                    .cloned()
                    .collect()
            }
        }
    }
}

pub(crate) use crate::reader_view::build_omniscient_physical_view;
pub use crate::view_helpers::{aggregate_claim_truths, eval_condition, local_name, term_str};
pub(crate) use crate::view_helpers::{
    aggregate_claim_truths_ref, expand_term_cow, is_covert_cause_ascii, is_sensitive_token_ascii,
    is_sys_quad, term_str_cow,
};
