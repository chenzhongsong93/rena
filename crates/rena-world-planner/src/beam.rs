use crate::actor_discovery::ActorDiscoveryContext;
use crate::bifurcation::probe_bifurcations_impl;
use crate::bottleneck::{check_static_unreachability, summarize_world_bottleneck};
use crate::goals::{collect_all_scalars, evaluate_goal, segment_to_delta};
use crate::turns::{
    search_multi_actor_turns_impl, verify_turn_witness_impl, MultiActorTurnSpec, TurnSearchOutcome,
    TurnWitness,
};
use rena_world_spi::{
    ActionArgValue, ActionGrounder, ActionInvocation, DynamicsKernel, EpistemicEngine, GoalSpec,
    HybridPlanner, IntegrationBudget, PlanSearchResult, PluginKind, PluginManifest, RenaPlugin,
    ScratchWorld, SearchBudget, SpiError, SpiResult, TippingPoint, WorldView, PLUGIN_CONTRACT_V1,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Left-brain ON-HDS hybrid planner implementing `rena_world_spi::HybridPlanner`.
pub struct BeamHybridPlanner {
    dynamics: Arc<dyn DynamicsKernel>,
    epistemic: Arc<dyn EpistemicEngine>,
    grounder: Arc<dyn ActionGrounder>,
}

impl RenaPlugin for BeamHybridPlanner {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.planner.beam".into(),
            group: "planner".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary:
                "Bounded beam/multi-actor hybrid planner with BottleneckCore and bifurcation probing"
                    .into(),
            capabilities: vec![
                "hybrid-planner".into(),
                "beam-search".into(),
                "bottleneck-core".into(),
                "bifurcation-probe".into(),
            ],
            dependencies: vec![
                "dynamics-kernel".into(),
                "epistemic-engine".into(),
                "action-grounder".into(),
            ],
        }
    }
}

impl BeamHybridPlanner {
    pub fn new(
        dynamics: Arc<dyn DynamicsKernel>,
        epistemic: Arc<dyn EpistemicEngine>,
        grounder: Arc<dyn ActionGrounder>,
    ) -> Self {
        Self {
            dynamics,
            epistemic,
            grounder,
        }
    }

    pub fn dynamics(&self) -> &dyn DynamicsKernel {
        self.dynamics.as_ref()
    }

    pub fn epistemic(&self) -> &dyn EpistemicEngine {
        self.epistemic.as_ref()
    }

    pub fn grounder(&self) -> &dyn ActionGrounder {
        self.grounder.as_ref()
    }

    pub fn search_multi_actor_turns(
        &self,
        scratch: &dyn ScratchWorld,
        spec: &MultiActorTurnSpec,
        budget: &SearchBudget,
    ) -> SpiResult<TurnSearchOutcome> {
        search_multi_actor_turns_impl(
            self.dynamics.as_ref(),
            self.epistemic.as_ref(),
            self.grounder.as_ref(),
            scratch,
            spec,
            budget,
        )
    }

    pub fn verify_turn_witness(
        &self,
        scratch: &dyn ScratchWorld,
        spec: &MultiActorTurnSpec,
        witness: &TurnWitness,
    ) -> SpiResult<BTreeMap<String, f64>> {
        verify_turn_witness_impl(
            self.dynamics.as_ref(),
            self.epistemic.as_ref(),
            self.grounder.as_ref(),
            scratch,
            spec,
            witness,
        )
    }
}

impl HybridPlanner for BeamHybridPlanner {
    fn search_witnesses(
        &self,
        scratch: &mut dyn ScratchWorld,
        goal: &GoalSpec,
        budget: &SearchBudget,
    ) -> SpiResult<PlanSearchResult> {
        let Some(bundle) = scratch.view().mechanisms().cloned() else {
            return Err(SpiError::NotFound("world missing MechanismBundle".into()));
        };
        if !bundle.action_schemas.is_empty() {
            let init_ctx = ActorDiscoveryContext::from_view(scratch.view());
            if init_ctx
                .discover_actors(scratch.view(), &bundle.action_schemas)
                .is_empty()
            {
                let ids: Vec<&str> = bundle
                    .action_schemas
                    .iter()
                    .map(|s| s.id.as_str())
                    .collect();
                return Err(SpiError::InvalidSchema(format!(
                    "NoDiscoverableActor: action_schemas {ids:?} matched 0 discoverable actor entities in the current world view"
                )));
            }
        }
        if let Some(core) =
            check_static_unreachability(scratch.view(), &bundle, &goal.target_expression)
        {
            return Ok(PlanSearchResult::Unreachable(core));
        }

        struct SeqNode {
            scratch: Box<dyn ScratchWorld>,
            actions: Vec<String>,
            score: f64,
        }

        let (init_ok, init_def) = evaluate_goal(scratch.view(), &goal.target_expression)?;
        if init_ok {
            return Ok(PlanSearchResult::FeasibleWitnesses(vec![Vec::new()]));
        }

        let dt = bundle.clock.integration_dt.max(0.05);
        let allowed_actor_set: Option<BTreeSet<String>> = if goal.allowed_actors.is_empty() {
            None
        } else {
            let px = scratch.view().prefixes();
            let mut set = BTreeSet::new();
            for a in &goal.allowed_actors {
                let trimmed = a.trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_string());
                    set.insert(px.expand(trimmed));
                }
            }
            (!set.is_empty()).then_some(set)
        };
        let excluded_schemas: BTreeSet<&str> = goal
            .exclude_schemas
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let mut beam = vec![SeqNode {
            scratch: scratch.clone_box(),
            actions: Vec::new(),
            score: init_def,
        }];
        let mut witnesses: Vec<Vec<String>> = Vec::new();
        let mut seen_witnesses = BTreeSet::new();
        let mut visited_heads = BTreeSet::new();
        visited_heads.insert(planner_state_fingerprint(scratch.view()));
        let mut expansions = 0usize;
        let mut truncated = false;
        let mut guard_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut best_deficit = init_def;
        let mut min_stocks = collect_all_scalars(scratch.view());

        for _depth in 0..budget.max_depth {
            let mut next_map: BTreeMap<String, SeqNode> = BTreeMap::new();

            // Pass A: try continuous hybrid flow-to-event transitions across ALL frontier nodes first
            // so discrete interventions can reach triggered threshold events before budget exhaustion.
            for node in &beam {
                if expansions >= budget.max_expansions {
                    break;
                }
                let remaining = (goal.horizon - node.scratch.view().current_time()).max(0.0);
                if remaining > 1e-6 {
                    let mut waited = node.scratch.clone_box();
                    let seg_ev = advance_to_next_event_or_horizon(
                        self.dynamics.as_ref(),
                        waited.as_mut(),
                        &bundle,
                        remaining,
                        dt,
                    )?;
                    expansions += 1;
                    let mut trace = node.actions.clone();
                    let label = match seg_ev {
                        Some((ev, t)) => format!("WAIT_EVENT({ev}@{t:.3})"),
                        None => format!("WAIT({remaining:.2})"),
                    };
                    trace.push(label);
                    let (ok, def) = evaluate_goal(waited.view(), &goal.target_expression)?;
                    best_deficit = best_deficit.min(def);
                    if ok && seen_witnesses.insert(trace.join(" -> ")) {
                        witnesses.push(trace);
                    } else if !ok {
                        let key = planner_state_fingerprint(waited.view());
                        if visited_heads.insert(key.clone()) {
                            next_map.insert(
                                key,
                                SeqNode {
                                    scratch: waited,
                                    actions: trace,
                                    score: def + 0.05,
                                },
                            );
                        }
                    }
                }
            }

            if !witnesses.is_empty() {
                witnesses.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
                return Ok(PlanSearchResult::FeasibleWitnesses(witnesses));
            }

            // Pass B: expand grounded discrete actions across frontier nodes.
            for node in &beam {
                if expansions >= budget.max_expansions {
                    break;
                }
                let px = node.scratch.view().prefixes();
                let node_ctx = ActorDiscoveryContext::from_view(node.scratch.view());
                let actors = node_ctx.discover_actors(node.scratch.view(), &bundle.action_schemas);
                for actor in actors {
                    if let Some(ref allowed) = allowed_actor_set {
                        let exp = px.expand(&actor);
                        if !allowed.contains(&actor) && !allowed.contains(&exp) {
                            continue;
                        }
                    }
                    let aview = self.epistemic.project_view(node.scratch.view(), &actor)?;
                    let grounded = self
                        .grounder
                        .ground_actions(&aview, &bundle.action_schemas)?;
                    for g in grounded {
                        if expansions >= budget.max_expansions {
                            break;
                        }
                        if excluded_schemas.contains(g.schema_id.as_str()) {
                            continue;
                        }
                        if let Some(ref allowed) = allowed_actor_set {
                            let arg_blocked = bundle
                                .action_schemas
                                .iter()
                                .find(|s| s.id == g.schema_id)
                                .is_some_and(|schema| {
                                    node_ctx.arg_violates_allowed_actors(
                                        node.scratch.view(),
                                        schema,
                                        &g.args,
                                        allowed,
                                    )
                                });
                            if arg_blocked {
                                continue;
                            }
                        }
                        expansions += 1;
                        let inv = ActionInvocation {
                            schema_id: g.schema_id.clone(),
                            actor: actor.clone(),
                            args: g.args.clone(),
                        };
                        let mut delta =
                            match self
                                .grounder
                                .apply_action(&aview, &inv, &bundle.action_schemas)
                            {
                                Ok(d) => d,
                                Err(e) => {
                                    *guard_counts
                                        .entry(format!("{}:{e}", g.schema_id))
                                        .or_default() += 1;
                                    continue;
                                }
                            };
                        rena_world_spi::disambiguate_delta_events(
                            &node.scratch.view().events(),
                            &mut delta,
                        );
                        let mut acted = node.scratch.clone_box();
                        acted.apply_delta(&delta)?;
                        let key = planner_state_fingerprint(acted.view());
                        if !visited_heads.insert(key.clone()) {
                            continue;
                        }
                        let mut trace = node.actions.clone();
                        trace.push(format!(
                            "{}({})",
                            g.schema_id,
                            format_args_compact(acted.view(), &g.args)
                        ));
                        let (ok, def) = evaluate_goal(acted.view(), &goal.target_expression)?;
                        best_deficit = best_deficit.min(def);
                        for (k, v) in collect_all_scalars(acted.view()) {
                            min_stocks
                                .entry(k)
                                .and_modify(|m| *m = m.min(v))
                                .or_insert(v);
                        }
                        if ok && seen_witnesses.insert(trace.join(" -> ")) {
                            witnesses.push(trace);
                        } else if !ok {
                            let mut action_score = def;
                            if delta.quad_deletes.is_empty() && delta.quad_inserts.is_empty() {
                                action_score += 0.1;
                            }
                            if next_map.get(&key).is_none_or(|p| action_score < p.score) {
                                next_map.insert(
                                    key,
                                    SeqNode {
                                        scratch: acted,
                                        actions: trace,
                                        score: action_score,
                                    },
                                );
                            }
                        }
                    }
                }
            }

            if !witnesses.is_empty() {
                witnesses.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
                return Ok(PlanSearchResult::FeasibleWitnesses(witnesses));
            }
            let mut next: Vec<SeqNode> = next_map.into_values().collect();
            next.sort_by(|a, b| a.score.total_cmp(&b.score));
            let width = budget.beam_width.max(1);
            if next.len() > width {
                truncated = true;
            }
            next.truncate(width);
            beam = next;
            if beam.is_empty() || expansions >= budget.max_expansions {
                break;
            }
        }

        if !beam.is_empty() {
            truncated = true;
        }

        if expansions >= budget.max_expansions || truncated {
            Ok(PlanSearchResult::BudgetExhausted)
        } else {
            Ok(PlanSearchResult::Unreachable(summarize_world_bottleneck(
                Some(scratch.view()),
                Some(&bundle),
                &goal.target_expression,
                best_deficit,
                &guard_counts,
                &min_stocks,
            )))
        }
    }

    fn probe_bifurcations(
        &self,
        scratch: &mut dyn ScratchWorld,
        horizon: f64,
        budget: &SearchBudget,
    ) -> SpiResult<Vec<TippingPoint>> {
        probe_bifurcations_impl(
            self.dynamics.as_ref(),
            self.epistemic.as_ref(),
            self.grounder.as_ref(),
            scratch,
            horizon,
            budget.max_expansions.max(16),
        )
    }
}

pub(crate) fn advance_to_next_event_or_horizon(
    dynamics: &dyn DynamicsKernel,
    scratch: &mut dyn ScratchWorld,
    bundle: &rena_world_spi::MechanismBundle,
    horizon: f64,
    dt: f64,
) -> SpiResult<Option<(String, f64)>> {
    let view = scratch.view();
    let compiled =
        dynamics.compile_from_view(view, &bundle.flow_templates, &bundle.threshold_rules)?;
    let snap = view.continuous_snapshot(&compiled.stock_keys);
    let budget = IntegrationBudget {
        dt,
        max_substeps: 10_000,
        root_tol: 1e-7,
        boundary_id: "hybrid-hop".into(),
        ..IntegrationBudget::default()
    };
    let seg = dynamics.integrate_until(&compiled, &snap, horizon, &budget)?;
    let first_event = seg
        .triggered
        .first()
        .map(|t| (t.emit_event.clone(), t.crossing_time));
    let delta = segment_to_delta(view, &seg, &compiled.stock_keys)?;
    scratch.apply_delta(&delta)?;
    Ok(first_event)
}

pub(crate) fn roll_child_dynamics(
    dynamics: &dyn DynamicsKernel,
    scratch: &mut dyn ScratchWorld,
    bundle: &rena_world_spi::MechanismBundle,
    duration: f64,
    dt: f64,
) -> SpiResult<()> {
    let mut remaining = duration.max(0.0);
    let mut budget = IntegrationBudget {
        dt,
        max_substeps: 10_000,
        root_tol: 1e-7,
        boundary_id: "beam-step".into(),
        ..IntegrationBudget::default()
    };
    for hop in 0..32usize {
        if remaining <= 1e-11 && hop > 0 {
            break;
        }
        let view = scratch.view();
        let compiled =
            dynamics.compile_from_view(view, &bundle.flow_templates, &bundle.threshold_rules)?;
        let snap = view.continuous_snapshot(&compiled.stock_keys);
        budget.boundary_id = format!("beam-step-{hop}");
        let seg = dynamics.integrate_until(&compiled, &snap, remaining, &budget)?;
        let elapsed = (seg.end_time - seg.start_time).max(0.0);
        let delta = segment_to_delta(view, &seg, &compiled.stock_keys)?;
        scratch.apply_delta(&delta)?;
        remaining = (remaining - elapsed).max(0.0);
        if remaining <= 1e-11 || elapsed <= 1e-12 {
            break;
        }
    }
    Ok(())
}

fn format_args_compact(view: &dyn WorldView, args: &BTreeMap<String, ActionArgValue>) -> String {
    args.iter()
        .map(|(k, v)| match v {
            ActionArgValue::Symbol(s) => format!("{k}={}", view.prefixes().compact(s)),
            other => format!("{k}={other:?}"),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Content-based planner deduplication key capturing time, triples, per-subject cognition,
/// and threshold state while intentionally excluding committed event history.
fn planner_state_fingerprint(view: &dyn WorldView) -> String {
    let mut hasher = Sha256::new();
    hasher.update(view.current_time().to_bits().to_le_bytes());

    let mut subjects = BTreeSet::new();
    let mut triple_lines = Vec::new();
    for q in view.state_quads() {
        if let rena_rdf::term::Term::NamedNode(sub) = &q.s {
            subjects.insert(sub.0.clone());
        }
        triple_lines.push(format!("{:?}|{}|{:?}", q.s, q.p.0, q.o));
    }
    triple_lines.sort();
    for line in triple_lines {
        hasher.update(line.len().to_le_bytes());
        hasher.update(line.as_bytes());
    }

    for holder in subjects {
        let mut items: Vec<(String, &'static str)> = view
            .cognition_for(&holder)
            .into_iter()
            .map(|a| (a.claim, a.truth.code()))
            .collect();
        if !items.is_empty() {
            items.sort();
            items.dedup();
            hasher.update(holder.len().to_le_bytes());
            hasher.update(holder.as_bytes());
            for (claim, truth) in items {
                hasher.update(claim.len().to_le_bytes());
                hasher.update(claim.as_bytes());
                hasher.update(truth.as_bytes());
            }
        }
    }

    let mut thresholds: Vec<_> = view.threshold_states().into_iter().collect();
    thresholds.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, st) in thresholds {
        hasher.update(id.len().to_le_bytes());
        hasher.update(id.as_bytes());
        hasher.update([u8::from(st.armed)]);
        hasher.update(st.ordinal.to_le_bytes());
        hasher.update(st.last_value.to_bits().to_le_bytes());
    }

    format!("{:x}", hasher.finalize())
}
