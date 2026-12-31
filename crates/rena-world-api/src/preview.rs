use crate::facade::WorldEngine;
use rena_rdf::term::NamedNode;
use rena_world_planner::segment_to_delta;
use rena_world_spi::{
    ActionConsequencePreview, ActionInvocation, ActorId, ActorView, BranchId, CompiledDynamics,
    FactValue, GroundedAction, IntegrationBudget, MechanismBundle, ScratchWorld, SpiError,
    SpiResult, WorldId, WorldView,
};
use rena_world_store_mem::{term_from_str_preserving_iri, MemBranchData, MemScratchWorld};
use std::collections::BTreeMap;

/// 视角受限动作后果前瞻（`T-08`）：
/// 仅基于 `ActorView`（视角投影后的可见事实与认知断言）构造独立主观 `MemScratchWorld` 推演，
/// 任何隐藏实体/隐藏存量/隐藏阈值绝不进入推演状态空间，数学上保证 100% 字节级非干涉（无步长分裂或 1-ULP 侧信道）。
pub(crate) fn preview_actions_for_epistemic(
    engine: &WorldEngine,
    world: &WorldId,
    branch: &BranchId,
    actor: &ActorId,
    grounded: &[GroundedAction],
    preview_horizon: f64,
    budget: &IntegrationBudget,
) -> SpiResult<Vec<ActionConsequencePreview>> {
    let store = engine.backend.as_world_store();
    let view = store.snapshot(world, branch)?;
    let bundle = view
        .mechanisms()
        .cloned()
        .ok_or_else(|| SpiError::NotFound("world branch missing MechanismBundle".into()))?;
    let base_actor_view = engine.epistemic.project_view(view.as_ref(), actor)?;
    let base_scalars = collect_visible_scalars(&base_actor_view);
    let base_subjective = build_subjective_scratch(&base_actor_view, view.as_ref(), Some(&bundle))?;

    let mut previews = Vec::with_capacity(grounded.len());
    for (idx, action) in grounded.iter().enumerate() {
        let mut sim = base_subjective.clone_box();
        let aview = engine.epistemic.project_view(sim.view(), actor)?;
        let inv = ActionInvocation {
            schema_id: action.schema_id.clone(),
            actor: actor.clone(),
            args: action.args.clone(),
        };
        let mut delta = engine
            .grounder
            .apply_action(&aview, &inv, &bundle.action_schemas)?;
        rena_world_spi::disambiguate_delta_events(&sim.view().events(), &mut delta);
        sim.apply_delta(&delta)?;

        let mut triggered_events: Vec<String> = Vec::new();
        let mut remaining = preview_horizon.max(0.0);
        for hop in 0..8 {
            if remaining <= 1e-11 {
                break;
            }
            let mut compiled = engine.dynamics.compile_from_view(
                sim.view(),
                &bundle.flow_templates,
                &bundle.threshold_rules,
            )?;
            prune_redacted_dynamics(&mut compiled);
            if compiled.flows.is_empty() && compiled.thresholds.is_empty() {
                break;
            }
            let snap = sim.view().continuous_snapshot(&compiled.stock_keys);
            let mut hop_budget = budget.clone();
            hop_budget.boundary_id = format!("preview-{idx}-{hop}");
            let seg = engine
                .dynamics
                .integrate_until(&compiled, &snap, remaining, &hop_budget)?;
            for trig in &seg.triggered {
                triggered_events.push(trig.emit_event.clone());
            }
            let seg_delta = segment_to_delta(sim.view(), &seg, &compiled.stock_keys)?;
            let elapsed = (seg.end_time - seg.start_time).max(0.0);
            sim.apply_delta(&seg_delta)?;
            remaining = (remaining - elapsed).max(0.0);
            if elapsed <= 1e-12 {
                break;
            }
        }

        let after_actor_view = engine.epistemic.project_view(sim.view(), actor)?;
        let after_scalars = collect_visible_scalars(&after_actor_view);

        let mut predicted_deltas = BTreeMap::new();
        for (k, &after_v) in &after_scalars {
            let before_v = base_scalars.get(k).copied().unwrap_or(0.0);
            let diff = after_v - before_v;
            if diff.abs() > 1e-12 {
                predicted_deltas.insert(k.clone(), diff);
            }
        }
        previews.push(ActionConsequencePreview {
            action_index: idx,
            predicted_deltas,
            triggered_events,
        });
    }
    Ok(previews)
}

pub(crate) fn build_subjective_scratch(
    actor_view: &ActorView,
    source_view: &dyn WorldView,
    bundle: Option<&MechanismBundle>,
) -> SpiResult<MemScratchWorld> {
    let mut data = MemBranchData::empty(
        actor_view.world_id.clone(),
        actor_view.branch_id.clone(),
        actor_view.prefixes.clone(),
        bundle.cloned(),
    );
    data.current_time = f64::from_bits(actor_view.current_time_bits);
    data.schema_quads = source_view.schema_quads().to_vec();
    for (s, p, v) in &actor_view.visible_facts {
        data.insert_triple(
            term_from_str_preserving_iri(&actor_view.prefixes, s),
            NamedNode::new(p.clone()),
            v.to_term(),
        );
    }
    if !actor_view.assertions.is_empty() {
        let cog_delta = rena_world_spi::WorldDelta {
            world_id: actor_view.world_id.clone(),
            branch_id: actor_view.branch_id.clone(),
            cognition_adds: actor_view.assertions.clone(),
            ..rena_world_spi::WorldDelta::default()
        };
        data.apply_delta(&cog_delta)?;
    }
    data.recompute_head();
    Ok(MemScratchWorld::from_branch_data(data))
}

fn prune_redacted_dynamics(compiled: &mut CompiledDynamics) {
    let scalars = &compiled.entity_scalars;
    compiled.flows.retain(|f| {
        let in_ok = f
            .inflow
            .as_ref()
            .is_none_or(|k| entity_has_scalar(scalars, &k.entity, &k.property));
        let out_ok = f
            .outflow
            .as_ref()
            .is_none_or(|k| entity_has_scalar(scalars, &k.entity, &k.property));
        in_ok && out_ok
    });
    compiled.thresholds.retain(|t| {
        let Some(stock_local) = extract_condition_stock_local(&t.rule.condition) else {
            return true;
        };
        entity_has_scalar(scalars, &t.matched_entity, stock_local)
    });
    compiled
        .stock_keys
        .retain(|k| entity_has_scalar(scalars, &k.entity, &k.property));
    compiled
        .stock_boundaries
        .retain(|k, _| entity_has_scalar(scalars, &k.entity, &k.property));
}

fn entity_has_scalar(
    scalars: &BTreeMap<String, BTreeMap<String, f64>>,
    entity: &str,
    prop: &str,
) -> bool {
    let Some(props) = scalars.get(entity) else {
        return false;
    };
    if props.contains_key(prop) {
        return true;
    }
    // 完整 IRI 严格全等匹配，避免不同命名空间下同名本地名误命中
    if prop.contains("://") || prop.starts_with("urn:") {
        return false;
    }
    let target_local = prop.rsplit([':', '#', '/']).next().unwrap_or(prop);
    props
        .keys()
        .any(|k| k.rsplit([':', '#', '/']).next().unwrap_or(k) == target_local)
}

fn extract_condition_stock_local(condition: &str) -> Option<&str> {
    let lhs = condition.split(['<', '>', '=', '!']).next()?.trim();
    if lhs.is_empty() {
        return None;
    }
    Some(lhs.rsplit(['.', ':', '#', '/']).next().unwrap_or(lhs))
}

fn collect_visible_scalars(actor_view: &ActorView) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for (s, p, v) in &actor_view.visible_facts {
        if let FactValue::Literal { lexical, .. } = v {
            if let Ok(num) = lexical.trim().parse::<f64>() {
                if num.is_finite() {
                    let s_short = actor_view.prefixes.compact(s);
                    let p_local = p.rsplit([':', '#', '/']).next().unwrap_or(p);
                    out.insert(format!("{s_short}.{p_local}"), num);
                }
            }
        }
    }
    out
}
