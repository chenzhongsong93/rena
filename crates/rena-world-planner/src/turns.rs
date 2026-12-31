use crate::beam::roll_child_dynamics;
use crate::bottleneck::{check_static_unreachability, summarize_world_bottleneck};
use crate::goals::{
    canonical_action_sha, collect_all_scalars, collect_scalars_from_quads,
    estimate_schema_guard_deficit_quads, evaluate_goal, evaluate_goal_with_quads, merge_deltas,
};
use rena_world_spi::{
    ActionArgValue, ActionGrounder, ActionInvocation, BottleneckCore, DynamicsKernel,
    EpistemicEngine, ScratchWorld, SearchBudget, SpiError, SpiResult, WorldDelta,
};
use std::collections::BTreeMap;

/// Binding for one selectable verb of an actor in a synchronized multi-actor turn.
#[derive(Debug, Clone)]
pub struct TurnActionOption {
    pub label: String,
    pub schema_id: String,
    pub args: BTreeMap<String, ActionArgValue>,
}

/// Per-actor options for a synchronized multi-actor turn.
#[derive(Debug, Clone)]
pub struct TurnActorSpec {
    pub actor_iri: String,
    pub options: Vec<TurnActionOption>,
}

/// Specification for synchronous multi-actor discrete + continuous hybrid planning.
#[derive(Debug, Clone)]
pub struct MultiActorTurnSpec {
    pub actors: Vec<TurnActorSpec>,
    pub exclusive_schemas: Vec<String>,
    pub phase_unlock_stock: Option<String>,
    pub guard_focus_pre_unlock: Vec<String>,
    pub guard_focus_post_unlock: Vec<String>,
    pub secondary_cost_props: Vec<String>,
    pub tertiary_alarm_key: Option<String>,
    pub goal_expr: String,
    pub step_duration: f64,
    pub max_turns: usize,
    pub max_solutions: usize,
}

/// Verified multi-actor turn-by-turn witness plan.
#[derive(Debug, Clone)]
pub struct TurnWitness {
    pub id: String,
    pub steps: Vec<Vec<(String, String)>>,
    pub final_scalars: BTreeMap<String, f64>,
    pub total_secondary_cost: f64,
    pub tertiary_alarm: f64,
    pub step_trace: Vec<BTreeMap<String, f64>>,
}

/// Outcome returned by `BeamHybridPlanner::search_multi_actor_turns`.
#[derive(Debug, Clone)]
pub enum TurnSearchOutcome {
    Feasible(Vec<TurnWitness>),
    Unreachable(BottleneckCore),
    BudgetExhausted(BottleneckCore),
}

struct FrontierNode {
    scratch: Box<dyn ScratchWorld>,
    steps: Vec<Vec<(String, String)>>,
    trace: Vec<BTreeMap<String, f64>>,
    score: f64,
}

/// Synchronized multi-actor bounded beam search running strictly through SPI plugins.
pub fn search_multi_actor_turns_impl(
    dynamics: &dyn DynamicsKernel,
    epistemic: &dyn EpistemicEngine,
    grounder: &dyn ActionGrounder,
    scratch: &dyn ScratchWorld,
    spec: &MultiActorTurnSpec,
    budget: &SearchBudget,
) -> SpiResult<TurnSearchOutcome> {
    let Some(bundle) = scratch.view().mechanisms().cloned() else {
        return Err(SpiError::NotFound("world missing MechanismBundle".into()));
    };
    if let Some(core) = check_static_unreachability(scratch.view(), &bundle, &spec.goal_expr) {
        return Ok(TurnSearchOutcome::Unreachable(core));
    }

    let dt = bundle.clock.integration_dt.max(0.05);
    let mut min_stocks = collect_all_scalars(scratch.view());
    let mut guard_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut best_deficit = evaluate_goal(scratch.view(), &spec.goal_expr)?.1;
    let mut beam = vec![FrontierNode {
        scratch: scratch.clone_box(),
        steps: Vec::new(),
        trace: Vec::new(),
        score: 0.0,
    }];
    let mut expansions = 0usize;
    let mut truncated = false;
    let max_turns = spec.max_turns.min(budget.max_depth.max(spec.max_turns));

    for _turn in 0..max_turns {
        let mut strata: [BTreeMap<String, FrontierNode>; 2] = [BTreeMap::new(), BTreeMap::new()];
        let mut solutions: Vec<TurnWitness> = Vec::new();

        for node in &beam {
            if expansions >= budget.max_expansions {
                break;
            }
            let Some(per_actor_valid) = collect_valid_actor_options(
                epistemic,
                grounder,
                node.scratch.view(),
                &spec.actors,
                &bundle.action_schemas,
                &mut guard_counts,
            )?
            else {
                continue;
            };

            let combos = combine_actor_deltas(&per_actor_valid, &spec.exclusive_schemas);
            for (chosen_pairs, mut combined_delta) in combos {
                if expansions >= budget.max_expansions {
                    break;
                }
                expansions += 1;

                let mut child = node.scratch.clone_box();
                rena_world_spi::disambiguate_delta_events(
                    &child.view().events(),
                    &mut combined_delta,
                );
                child.apply_delta(&combined_delta)?;
                roll_child_dynamics(dynamics, child.as_mut(), &bundle, spec.step_duration, dt)?;

                let mut next_steps = node.steps.clone();
                next_steps.push(chosen_pairs);
                let child_view = child.view();
                let child_quads = child_view.state_quads();
                let child_scalars = collect_scalars_from_quads(child_view.prefixes(), &child_quads);
                for (k, v) in &child_scalars {
                    min_stocks
                        .entry(k.clone())
                        .and_modify(|m| *m = m.min(*v))
                        .or_insert(*v);
                }
                let mut next_trace = node.trace.clone();
                next_trace.push(child_scalars.clone());

                let (goal_ok, goal_def) =
                    evaluate_goal_with_quads(child_view.prefixes(), &child_quads, &spec.goal_expr)?;
                best_deficit = best_deficit.min(goal_def);

                if goal_ok {
                    solutions.push(build_witness(spec, next_steps, child_scalars, next_trace));
                    continue;
                }

                let unlocked =
                    is_phase_unlocked(&child_scalars, spec.phase_unlock_stock.as_deref());
                let focus = if unlocked {
                    &spec.guard_focus_post_unlock
                } else {
                    &spec.guard_focus_pre_unlock
                };
                let guard_def = estimate_schema_guard_deficit_quads(
                    &child_quads,
                    &bundle.action_schemas,
                    focus,
                );
                let sec_cost = sum_matching_props(&child_scalars, &spec.secondary_cost_props);
                let ready = unlocked && guard_def <= 1e-6;
                let score = if ready { -10.0 } else { 0.0 }
                    + 3.0 * guard_def
                    + 0.4 * goal_def
                    + 0.35 * sec_cost;

                let key = bucket_key(&child_scalars, unlocked);
                let stratum = if unlocked {
                    &mut strata[1]
                } else {
                    &mut strata[0]
                };
                if stratum.get(&key).is_none_or(|prev| score < prev.score) {
                    stratum.insert(
                        key,
                        FrontierNode {
                            scratch: child,
                            steps: next_steps,
                            trace: next_trace,
                            score,
                        },
                    );
                }
            }
        }

        if !solutions.is_empty() {
            solutions.sort_by(|a, b| {
                a.steps
                    .len()
                    .cmp(&b.steps.len())
                    .then_with(|| a.total_secondary_cost.total_cmp(&b.total_secondary_cost))
                    .then_with(|| a.tertiary_alarm.total_cmp(&b.tertiary_alarm))
                    .then_with(|| a.id.cmp(&b.id))
            });
            solutions.truncate(spec.max_solutions.max(1));
            return Ok(TurnSearchOutcome::Feasible(solutions));
        }

        let [s0, s1] = strata;
        let mut v0: Vec<FrontierNode> = s0.into_values().collect();
        v0.sort_by(|a, b| a.score.total_cmp(&b.score));
        let cap0 = budget.beam_width / 2;
        if v0.len() > cap0 {
            truncated = true;
        }
        v0.truncate(cap0);

        let mut v1: Vec<FrontierNode> = s1.into_values().collect();
        v1.sort_by(|a, b| a.score.total_cmp(&b.score));
        let cap1 = budget.beam_width.saturating_sub(v0.len());
        if v1.len() > cap1 {
            truncated = true;
        }
        v1.truncate(cap1);

        beam = v0;
        beam.extend(v1);
        if beam.is_empty() || expansions >= budget.max_expansions {
            break;
        }
    }

    if !beam.is_empty() {
        truncated = true;
    }

    let core = summarize_world_bottleneck(
        Some(scratch.view()),
        Some(&bundle),
        &spec.goal_expr,
        best_deficit,
        &guard_counts,
        &min_stocks,
    );
    if expansions >= budget.max_expansions || truncated {
        Ok(TurnSearchOutcome::BudgetExhausted(core))
    } else {
        Ok(TurnSearchOutcome::Unreachable(core))
    }
}

/// Independently replays every turn of a witness over fresh `ScratchWorld` and validates goal.
pub fn verify_turn_witness_impl(
    dynamics: &dyn DynamicsKernel,
    epistemic: &dyn EpistemicEngine,
    grounder: &dyn ActionGrounder,
    scratch: &dyn ScratchWorld,
    spec: &MultiActorTurnSpec,
    witness: &TurnWitness,
) -> SpiResult<BTreeMap<String, f64>> {
    let Some(bundle) = scratch.view().mechanisms().cloned() else {
        return Err(SpiError::NotFound("world missing MechanismBundle".into()));
    };
    if witness.steps.is_empty() || witness.steps.len() > spec.max_turns {
        return Err(SpiError::PreconditionFailed(format!(
            "witness step count {} out of bounds 1..={}",
            witness.steps.len(),
            spec.max_turns
        )));
    }

    let mut sim = scratch.clone_box();
    let dt = bundle.clock.integration_dt.max(0.05);
    for (turn_idx, row) in witness.steps.iter().enumerate() {
        if row.len() != spec.actors.len() {
            return Err(SpiError::PreconditionFailed(format!(
                "turn {turn_idx} expected {} actor actions",
                spec.actors.len()
            )));
        }
        let mut exclusive_counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut merged: Option<WorldDelta> = None;

        for (actor_spec, (actor_iri, label)) in spec.actors.iter().zip(row.iter()) {
            if actor_spec.actor_iri != *actor_iri {
                return Err(SpiError::PreconditionFailed("actor order mismatch".into()));
            }
            let opt = actor_spec
                .options
                .iter()
                .find(|o| &o.label == label)
                .ok_or_else(|| SpiError::NotFound(format!("unknown action label '{label}'")))?;
            if spec.exclusive_schemas.contains(&opt.schema_id) {
                let c = exclusive_counts.entry(opt.schema_id.as_str()).or_default();
                *c += 1;
                if *c > 1 {
                    return Err(SpiError::PreconditionFailed(format!(
                        "exclusive resource violation for '{}' at turn {turn_idx}",
                        opt.schema_id
                    )));
                }
            }
            let aview = epistemic.project_view(sim.view(), actor_iri)?;
            let inv = ActionInvocation {
                schema_id: opt.schema_id.clone(),
                actor: actor_iri.clone(),
                args: opt.args.clone(),
            };
            let delta = grounder.apply_action(&aview, &inv, &bundle.action_schemas)?;
            merged = Some(match merged {
                None => delta,
                Some(prev) => merge_deltas(&prev, &delta),
            });
        }

        if let Some(mut d) = merged {
            rena_world_spi::disambiguate_delta_events(&sim.view().events(), &mut d);
            sim.apply_delta(&d)?;
        }
        roll_child_dynamics(dynamics, sim.as_mut(), &bundle, spec.step_duration, dt)?;
    }

    let (ok, deficit) = evaluate_goal(sim.view(), &spec.goal_expr)?;
    if !ok {
        return Err(SpiError::PreconditionFailed(format!(
            "witness failed goal '{}' after replay (deficit={deficit:.4})",
            spec.goal_expr
        )));
    }
    Ok(collect_all_scalars(sim.view()))
}

type ActorOptionDeltas<'a> = Vec<Vec<(&'a TurnActionOption, WorldDelta)>>;

fn collect_valid_actor_options<'a>(
    epistemic: &dyn EpistemicEngine,
    grounder: &dyn ActionGrounder,
    view: &dyn rena_world_spi::WorldView,
    actors: &'a [TurnActorSpec],
    schemas: &[rena_world_spi::ActionSchema],
    guard_counts: &mut BTreeMap<String, usize>,
) -> SpiResult<Option<ActorOptionDeltas<'a>>> {
    let mut per_actor = Vec::with_capacity(actors.len());
    for actor in actors {
        let aview = epistemic.project_view(view, &actor.actor_iri)?;
        let mut opts = Vec::new();
        for opt in &actor.options {
            let inv = ActionInvocation {
                schema_id: opt.schema_id.clone(),
                actor: actor.actor_iri.clone(),
                args: opt.args.clone(),
            };
            match grounder.apply_action(&aview, &inv, schemas) {
                Ok(delta) => opts.push((opt, delta)),
                Err(err) => {
                    let msg = err.to_string();
                    let short = msg
                        .split("precondition '")
                        .nth(1)
                        .and_then(|s| s.strip_suffix('\''))
                        .unwrap_or(&msg)
                        .to_string();
                    *guard_counts
                        .entry(format!("{}:{short}", opt.schema_id))
                        .or_default() += 1;
                }
            }
        }
        if opts.is_empty() {
            return Ok(None);
        }
        per_actor.push(opts);
    }
    Ok(Some(per_actor))
}

fn combine_actor_deltas(
    per_actor: &[Vec<(&TurnActionOption, WorldDelta)>],
    exclusive_schemas: &[String],
) -> Vec<(Vec<(String, String)>, WorldDelta)> {
    let mut out = Vec::new();
    if per_actor.len() == 2 {
        for (o0, d0) in &per_actor[0] {
            for (o1, d1) in &per_actor[1] {
                if o0.schema_id == o1.schema_id && exclusive_schemas.contains(&o0.schema_id) {
                    continue;
                }
                let a0 = o0
                    .args
                    .get("actor")
                    .and_then(|v| v.as_symbol())
                    .unwrap_or("actor0");
                let a1 = o1
                    .args
                    .get("actor")
                    .and_then(|v| v.as_symbol())
                    .unwrap_or("actor1");
                out.push((
                    vec![
                        (a0.to_string(), o0.label.clone()),
                        (a1.to_string(), o1.label.clone()),
                    ],
                    merge_deltas(d0, d1),
                ));
            }
        }
    }
    out
}

fn build_witness(
    spec: &MultiActorTurnSpec,
    steps: Vec<Vec<(String, String)>>,
    final_scalars: BTreeMap<String, f64>,
    trace: Vec<BTreeMap<String, f64>>,
) -> TurnWitness {
    let sec_cost = sum_matching_props(&final_scalars, &spec.secondary_cost_props);
    let alarm_val = spec
        .tertiary_alarm_key
        .as_deref()
        .and_then(|k| final_scalars.get(k).copied())
        .unwrap_or(0.0);
    let canon = steps
        .iter()
        .map(|row| {
            row.iter()
                .map(|(a, l)| format!("{a}={l}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(";");
    TurnWitness {
        id: format!("W-{}", &canonical_action_sha(&canon)[..8]),
        steps,
        final_scalars,
        total_secondary_cost: sec_cost,
        tertiary_alarm: alarm_val,
        step_trace: trace,
    }
}

fn is_phase_unlocked(scalars: &BTreeMap<String, f64>, unlock_prop: Option<&str>) -> bool {
    unlock_prop.is_some_and(|p| scalars.iter().any(|(k, v)| k.ends_with(p) && *v >= 0.5))
}

fn sum_matching_props(scalars: &BTreeMap<String, f64>, props: &[String]) -> f64 {
    scalars
        .iter()
        .filter(|(k, _)| props.iter().any(|p| k.ends_with(p.as_str())))
        .map(|(_, v)| *v)
        .sum()
}

fn bucket_key(scalars: &BTreeMap<String, f64>, unlocked: bool) -> String {
    let (mut b, mut a) = (0.0, 0.0);
    let mut fatigues = Vec::new();
    for (k, v) in scalars {
        if k.ends_with(".backlog") {
            b = *v;
        } else if k.ends_with(".alarm") {
            a = *v;
        } else if k.ends_with(".fatigue") {
            fatigues.push((k.as_str(), *v));
        }
    }
    fatigues.sort_by(|x, y| x.0.cmp(y.0));
    let f0 = fatigues.first().map(|x| x.1).unwrap_or(0.0);
    let f1 = fatigues.get(1).map(|x| x.1).unwrap_or(0.0);
    format!(
        "{}|{}|{}|{}|{}",
        u8::from(unlocked),
        (b * 4.0).round() as i64,
        (a * 4.0).round() as i64,
        (f0 * 3.0).round() as i64,
        (f1 * 3.0).round() as i64
    )
}
