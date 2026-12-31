use crate::actor_discovery::ActorDiscoveryContext;
use crate::goals::{collect_all_scalars, segment_to_delta};
use rena_world_spi::{
    ActionGrounder, ActionInvocation, DynamicsKernel, EpistemicEngine, IntegrationBudget,
    ScratchWorld, SpiResult, TippingPoint,
};
use std::collections::{BTreeMap, BTreeSet};

/// Probes sensitivity tipping points (butterfly-effect bifurcations) across legal actor interventions.
pub fn probe_bifurcations_impl(
    dynamics: &dyn DynamicsKernel,
    epistemic: &dyn EpistemicEngine,
    grounder: &dyn ActionGrounder,
    scratch: &mut dyn ScratchWorld,
    horizon: f64,
    max_candidates: usize,
) -> SpiResult<Vec<TippingPoint>> {
    let Some(bundle) = scratch.view().mechanisms().cloned() else {
        return Ok(Vec::new());
    };
    let dt = bundle.clock.integration_dt.max(0.05);

    // 1. Roll unperturbed baseline forward to `horizon`.
    let mut base = scratch.clone_box();
    let (base_scalars, base_events) =
        roll_with_events(dynamics, base.as_mut(), &bundle, horizon, dt)?;
    let base_event_map: BTreeMap<String, f64> = base_events.into_iter().collect();

    // 2. Collect all actors with grounded actions in current view.
    let actors = ActorDiscoveryContext::from_view(scratch.view())
        .discover_actors(scratch.view(), &bundle.action_schemas);
    let mut points = Vec::new();
    let mut tested = BTreeSet::new();

    for actor in actors {
        let actor_view = epistemic.project_view(scratch.view(), &actor)?;
        let grounded = grounder.ground_actions(&actor_view, &bundle.action_schemas)?;
        for g in grounded {
            let key = format!("{}:{:?}", g.schema_id, g.args);
            if !tested.insert(key) {
                continue;
            }
            if points.len() >= max_candidates {
                break;
            }
            let mut branch = scratch.clone_box();
            let inv = ActionInvocation {
                schema_id: g.schema_id.clone(),
                actor: actor.clone(),
                args: g.args.clone(),
            };
            let mut delta = grounder.apply_action(&actor_view, &inv, &bundle.action_schemas)?;
            rena_world_spi::disambiguate_delta_events(&branch.view().events(), &mut delta);
            branch.apply_delta(&delta)?;
            let (cand_scalars, cand_events) =
                roll_with_events(dynamics, branch.as_mut(), &bundle, horizon, dt)?;

            let score =
                compute_sensitivity(&base_scalars, &cand_scalars, &base_event_map, &cand_events);
            if score <= 1e-9 {
                continue;
            }

            let earliest_ev_time = cand_events.iter().map(|(_, t)| *t).fold(horizon, f64::min);
            let args_summary: Vec<String> =
                g.args.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
            points.push(TippingPoint {
                intervention_summary: format!("{}({})", g.schema_id, args_summary.join(", ")),
                critical_time: earliest_ev_time,
                sensitivity_score: score,
            });
        }
    }

    points.sort_by(|a, b| {
        b.sensitivity_score
            .total_cmp(&a.sensitivity_score)
            .then_with(|| a.intervention_summary.cmp(&b.intervention_summary))
    });
    points.dedup_by(|a, b| {
        a.intervention_summary == b.intervention_summary
            && (a.critical_time - b.critical_time).abs() < 1e-12
            && (a.sensitivity_score - b.sensitivity_score).abs() < 1e-12
    });
    Ok(points)
}

type RollSummary = (BTreeMap<String, f64>, Vec<(String, f64)>);

fn roll_with_events(
    dynamics: &dyn DynamicsKernel,
    scratch: &mut dyn ScratchWorld,
    bundle: &rena_world_spi::MechanismBundle,
    horizon: f64,
    dt: f64,
) -> SpiResult<RollSummary> {
    let mut remaining = horizon.max(0.0);
    let mut events = Vec::new();
    let mut budget = IntegrationBudget {
        dt,
        max_substeps: 10_000,
        root_tol: 1e-7,
        boundary_id: "bifurcation".into(),
        ..IntegrationBudget::default()
    };
    for hop in 0..64usize {
        if remaining <= 1e-11 && hop > 0 {
            break;
        }
        let view = scratch.view();
        let compiled =
            dynamics.compile_from_view(view, &bundle.flow_templates, &bundle.threshold_rules)?;
        let snap = view.continuous_snapshot(&compiled.stock_keys);
        budget.boundary_id = format!("bifurcation-{hop}");
        let seg = dynamics.integrate_until(&compiled, &snap, remaining, &budget)?;
        for trig in &seg.triggered {
            events.push((trig.emit_event.clone(), trig.crossing_time));
        }
        let elapsed = (seg.end_time - seg.start_time).max(0.0);
        let delta = segment_to_delta(view, &seg, &compiled.stock_keys)?;
        scratch.apply_delta(&delta)?;
        remaining = (remaining - elapsed).max(0.0);
        if remaining <= 1e-11 || elapsed <= 1e-12 {
            break;
        }
    }
    Ok((collect_all_scalars(scratch.view()), events))
}

fn compute_sensitivity(
    base_scalars: &BTreeMap<String, f64>,
    cand_scalars: &BTreeMap<String, f64>,
    base_events: &BTreeMap<String, f64>,
    cand_events: &[(String, f64)],
) -> f64 {
    let mut scalar_shift = 0.0;
    for (k, b_val) in base_scalars {
        if let Some(c_val) = cand_scalars.get(k) {
            let denom = b_val.abs().max(1.0);
            scalar_shift += (c_val - b_val).abs() / denom;
        }
    }
    let cand_event_map: BTreeMap<String, f64> = cand_events.iter().cloned().collect();
    let mut event_shift = 0.0;
    for (ev, ct) in &cand_event_map {
        match base_events.get(ev) {
            None => event_shift += 2.0,
            Some(bt) => event_shift += (ct - bt).abs() * 0.2,
        }
    }
    for ev in base_events.keys() {
        if !cand_event_map.contains_key(ev) {
            event_shift += 2.0;
        }
    }
    scalar_shift + event_shift
}
