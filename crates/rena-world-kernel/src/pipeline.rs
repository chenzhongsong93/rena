use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    ActionGrounder, ActionInvocation, ActionSchema, ActorId, ActorView, AdmissionHook, BranchId,
    CognitionAssertion, CommitReceipt, CommittedEvent, DynamicsKernel, EpistemicEngine,
    EpistemicKind, FlowTemplate, GraphEffect, GroundedAction, HeadDigest, IntegrationBudget,
    IntegrationSegment, IntentKind, IntentRecord, PrefixMap, SpiError, SpiResult, StepContext,
    StepReceiptMeta, StockKey, ThresholdRule, TriggeredThreshold, Truth4, WorldCommitEnvelope,
    WorldDelta, WorldId, WorldStore, WorldView, XSD_DOUBLE,
};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Aggregate summary returned by `WorldKernel::advance_continuous` across event boundaries.
#[derive(Debug, Clone)]
pub struct AdvanceSummary {
    pub initial_head: HeadDigest,
    pub final_head: HeadDigest,
    pub final_time: f64,
    pub segments: Vec<IntegrationSegment>,
    pub triggered: Vec<TriggeredThreshold>,
    pub receipts: Vec<CommitReceipt>,
}

/// Ultra-thin dependency-inverted ON-HDS orchestration kernel (L5a).
pub struct WorldKernel {
    pub(crate) store: Arc<dyn WorldStore>,
    pub(crate) dynamics: Arc<dyn DynamicsKernel>,
    pub(crate) epistemic: Arc<dyn EpistemicEngine>,
    pub(crate) grounder: Arc<dyn ActionGrounder>,
    pub(crate) hooks: Vec<Arc<dyn AdmissionHook>>,
}

impl WorldKernel {
    pub fn new(
        store: Arc<dyn WorldStore>,
        dynamics: Arc<dyn DynamicsKernel>,
        epistemic: Arc<dyn EpistemicEngine>,
        grounder: Arc<dyn ActionGrounder>,
    ) -> Self {
        Self {
            store,
            dynamics,
            epistemic,
            grounder,
            hooks: Vec::new(),
        }
    }

    pub fn with_hook(mut self, hook: Arc<dyn AdmissionHook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn snapshot(&self, world: &WorldId, branch: &BranchId) -> SpiResult<Box<dyn WorldView>> {
        self.store.snapshot(world, branch)
    }

    pub fn fork_branch(
        &self,
        world: &WorldId,
        from_branch: &BranchId,
        new_branch: &BranchId,
    ) -> SpiResult<HeadDigest> {
        self.store.fork_branch(world, from_branch, new_branch)
    }

    pub fn project_actor_view(
        &self,
        world: &WorldId,
        branch: &BranchId,
        actor: &ActorId,
    ) -> SpiResult<ActorView> {
        let view = self.store.snapshot(world, branch)?;
        self.epistemic.project_view(view.as_ref(), actor)
    }

    pub fn ground_actions_for(
        &self,
        world: &WorldId,
        branch: &BranchId,
        actor: &ActorId,
        schemas: &[ActionSchema],
    ) -> SpiResult<Vec<GroundedAction>> {
        let actor_view = self.project_actor_view(world, branch, actor)?;
        self.grounder.ground_actions(&actor_view, schemas)
    }

    pub fn apply_action_step(
        &self,
        world: &WorldId,
        branch: &BranchId,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
        operation_id: impl Into<String>,
    ) -> SpiResult<CommitReceipt> {
        self.apply_action_step_with_cursor(world, branch, invocation, schemas, operation_id, None)
    }

    pub fn apply_action_step_with_cursor(
        &self,
        world: &WorldId,
        branch: &BranchId,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
        operation_id: impl Into<String>,
        reveal_cursor: Option<u64>,
    ) -> SpiResult<CommitReceipt> {
        let op_id = operation_id.into();
        let view = self.store.snapshot(world, branch)?;
        let expected_head = view.head_digest().clone();
        let ctx = StepContext {
            world_id: world.clone(),
            branch_id: branch.clone(),
            expected_head: expected_head.clone(),
            actor: Some(invocation.actor.clone()),
            operation_id: op_id.clone(),
            caller: crate::hooks::current_active_caller(),
        };
        self.run_before_hooks(&ctx)?;

        let actor_view = self
            .epistemic
            .project_view(view.as_ref(), &invocation.actor)?;
        let mut delta =
            self.grounder
                .apply_action_in_world(view.as_ref(), &actor_view, invocation, schemas)?;
        if let Some(rc) = reveal_cursor {
            delta.reveal_cursor = Some(rc);
            for ev in &mut delta.events {
                if ev.reveal_cursor.is_none() {
                    ev.reveal_cursor = Some(rc);
                }
            }
        }
        self.run_after_hooks(&ctx, &delta)?;

        let cause = format!("action:{}", invocation.schema_id);
        let mut intent = IntentRecord::new(
            0,
            &op_id,
            Some(invocation.actor.clone()),
            &cause,
            IntentKind::StepAction {
                invocation: invocation.clone(),
            },
        );
        intent.reveal_cursor = reveal_cursor;
        let envelope = WorldCommitEnvelope::from_delta(
            delta,
            StepReceiptMeta {
                operation_id: op_id,
                actor: Some(invocation.actor.clone()),
                cause,
            },
        )
        .with_intent(intent);
        self.store.commit_envelope(&expected_head, &envelope)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn advance_continuous(
        &self,
        world: &WorldId,
        branch: &BranchId,
        duration: f64,
        templates: &[FlowTemplate],
        rules: &[ThresholdRule],
        budget: &IntegrationBudget,
        op_prefix: &str,
    ) -> SpiResult<AdvanceSummary> {
        if !duration.is_finite() || duration < 0.0 {
            return Err(SpiError::NonFiniteNumber(format!(
                "advance duration must be finite non-negative, got {duration}"
            )));
        }
        let initial_view = self.store.snapshot(world, branch)?;
        let initial_head = initial_view.head_digest().clone();
        let mut final_head = initial_head.clone();
        let mut final_time = initial_view.current_time();
        let mut remaining = duration;
        let mut segments = Vec::new();
        let mut triggered = Vec::new();
        let mut receipts = Vec::new();

        for hop in 0..128usize {
            if remaining <= 1e-11 && hop > 0 {
                break;
            }
            let view = self.store.snapshot(world, branch)?;
            let expected_head = view.head_digest().clone();
            let op_id = format!("{op_prefix}:hop-{hop}");
            let ctx = StepContext {
                world_id: world.clone(),
                branch_id: branch.clone(),
                expected_head: expected_head.clone(),
                actor: None,
                operation_id: op_id.clone(),
                caller: crate::hooks::current_active_caller(),
            };
            self.run_before_hooks(&ctx)?;

            let compiled = self
                .dynamics
                .compile_from_view(view.as_ref(), templates, rules)?;
            let snap = view.continuous_snapshot(&compiled.stock_keys);
            let seg = self
                .dynamics
                .integrate_until(&compiled, &snap, remaining, budget)?;

            let delta = build_segment_delta(view.as_ref(), &seg, &compiled.stock_keys)?;
            self.run_after_hooks(&ctx, &delta)?;

            let elapsed = seg.end_time - seg.start_time;
            let intent = IntentRecord::new(
                0,
                &op_id,
                None,
                "continuous_advance",
                IntentKind::ContinuousAdvance {
                    duration: elapsed.max(0.0),
                    budget: budget.clone(),
                },
            );
            let envelope = WorldCommitEnvelope::from_delta(
                delta,
                StepReceiptMeta {
                    operation_id: op_id,
                    actor: None,
                    cause: "continuous_advance".into(),
                },
            )
            .with_intent(intent);
            let receipt = self.store.commit_envelope(&expected_head, &envelope)?;
            remaining = (remaining - elapsed).max(0.0);
            final_head = receipt.new_head.clone();
            final_time = receipt.committed_time;

            triggered.extend(seg.triggered.iter().cloned());
            segments.push(seg);
            receipts.push(receipt);

            if remaining <= 1e-11 {
                break;
            }
        }

        if remaining > 1e-6 {
            return Err(SpiError::BudgetExhausted(
                "advance_continuous exceeded 128 hybrid event hops".into(),
            ));
        }

        Ok(AdvanceSummary {
            initial_head,
            final_head,
            final_time,
            segments,
            triggered,
            receipts,
        })
    }

    pub(crate) fn run_before_hooks(&self, ctx: &StepContext) -> SpiResult<()> {
        for hook in &self.hooks {
            hook.before_step(ctx)?;
        }
        Ok(())
    }

    pub(crate) fn run_after_hooks(
        &self,
        ctx: &StepContext,
        proposed: &WorldDelta,
    ) -> SpiResult<()> {
        for hook in &self.hooks {
            hook.after_step(ctx, proposed)?;
        }
        Ok(())
    }
}

pub(crate) fn build_segment_delta(
    view: &dyn WorldView,
    seg: &IntegrationSegment,
    tracked_keys: &[StockKey],
) -> SpiResult<WorldDelta> {
    let mut delta = WorldDelta {
        world_id: view.world_id().clone(),
        branch_id: view.branch_id().clone(),
        new_time: Some(seg.end_time),
        threshold_updates: seg.threshold_states.clone(),
        ..WorldDelta::default()
    };

    for key in tracked_keys {
        if let Some(&new_val) = seg.stocks.get(key) {
            let subj = Term::NamedNode(NamedNode::new(key.entity.clone()));
            let pred = NamedNode::new(key.property.clone());
            for old_o in view.object_values(&key.entity, &key.property) {
                delta
                    .quad_deletes
                    .push(Quad::triple(subj.clone(), pred.clone(), old_o));
            }
            delta.quad_inserts.push(Quad::triple(
                subj,
                pred,
                Term::Literal(double_literal(new_val)),
            ));
        }
    }

    let state_quads = view.state_quads();
    for trig in &seg.triggered {
        for eff in &trig.effects {
            apply_threshold_effect(view, &state_quads, &trig.target_entity, eff, &mut delta)?;
        }
        delta.events.push(CommittedEvent {
            event_id: trig.key.index()?,
            kind: trig.emit_event.clone(),
            time: trig.crossing_time,
            target_entity: trig.target_entity.clone(),
            cause_ref: Some(trig.rule_id.clone()),
            summary: format!(
                "Threshold '{}' fired '{}' on {} at t={:.4}",
                trig.rule_id, trig.emit_event, trig.target_entity, trig.crossing_time
            ),
            head_digest: String::new(),
            ..CommittedEvent::default()
        });
    }

    Ok(delta)
}

fn apply_threshold_effect(
    view: &dyn WorldView,
    state_quads: &[Quad],
    target_entity: &str,
    eff: &GraphEffect,
    delta: &mut WorldDelta,
) -> SpiResult<()> {
    let prefixes = view.prefixes();
    match eff {
        GraphEffect::SetProperty {
            target,
            predicate,
            value,
        } => {
            let ent_iri = resolve_threshold_target(prefixes, target_entity, target);
            let pred_iri = resolve_pred_for_entity(prefixes, state_quads, &ent_iri, predicate);
            let val_iri = resolve_value_for_entity(prefixes, &ent_iri, value);
            replace_threshold_quad(
                view,
                delta,
                &ent_iri,
                &pred_iri,
                Term::NamedNode(NamedNode::new(val_iri)),
            );
        }
        GraphEffect::SetScalar {
            target,
            stock,
            value,
        } => {
            if !value.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "threshold SetScalar requires finite value".into(),
                ));
            }
            let ent_iri = resolve_threshold_target(prefixes, target_entity, target);
            let pred_iri = resolve_pred_for_entity(prefixes, state_quads, &ent_iri, stock);
            replace_threshold_quad(
                view,
                delta,
                &ent_iri,
                &pred_iri,
                Term::Literal(double_literal(*value)),
            );
        }
        GraphEffect::JumpStock {
            target,
            stock,
            delta: fixed_delta,
            delta_factor,
            ..
        } => {
            let ent_iri = resolve_threshold_target(prefixes, target_entity, target);
            let pred_iri = resolve_pred_for_entity(prefixes, state_quads, &ent_iri, stock);
            let current = current_scalar_for_threshold(view, delta, &ent_iri, &pred_iri)
                .ok_or_else(|| {
                    SpiError::UnknownProperty(format!("missing numeric stock {ent_iri}.{stock}"))
                })?;
            let change = if let Some(d) = fixed_delta {
                *d
            } else if let Some(f) = delta_factor {
                current * f
            } else {
                0.0
            };
            let next = current + change;
            if !next.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "threshold JumpStock produced non-finite value".into(),
                ));
            }
            replace_threshold_quad(
                view,
                delta,
                &ent_iri,
                &pred_iri,
                Term::Literal(double_literal(next)),
            );
        }
        GraphEffect::RecordReport {
            holder,
            claim,
            truth,
            source,
        } => {
            let holder_iri = resolve_threshold_target(prefixes, target_entity, holder);
            let claim_iri = resolve_value_for_entity(prefixes, &holder_iri, claim);
            let source_iri = resolve_threshold_target(prefixes, target_entity, source);
            let truth_val = Truth4::from_code(truth)?;
            let t = delta.new_time.unwrap_or_else(|| view.current_time());
            delta.cognition_adds.push(CognitionAssertion {
                id: format!(
                    "urn:rena:cognition:th:{}:{}:{}",
                    t.to_bits(),
                    local_name(&holder_iri),
                    local_name(&claim_iri)
                ),
                holder: holder_iri,
                kind: EpistemicKind::Report,
                claim: claim_iri,
                truth: truth_val,
                source: Some(source_iri),
                timestamp_key: Some(format!("{t:.4}")),
            });
        }
        GraphEffect::SetRoutesFromStatus { from, value } => {
            let from_iri = resolve_threshold_target(prefixes, target_entity, from);
            let new_status_iri = resolve_value_for_entity(prefixes, &from_iri, value);
            let mut routes = BTreeSet::new();
            for q in state_quads {
                if local_name(&q.p.0) == "from" && term_iri(&q.o).as_deref() == Some(&from_iri) {
                    if let Some(r) = term_iri(&q.s) {
                        routes.insert(r);
                    }
                }
            }
            for r in routes {
                let pred = resolve_pred_for_entity(prefixes, state_quads, &r, "status");
                replace_threshold_quad(
                    view,
                    delta,
                    &r,
                    &pred,
                    Term::NamedNode(NamedNode::new(new_status_iri.clone())),
                );
            }
        }
    }
    Ok(())
}

fn replace_threshold_quad(
    view: &dyn WorldView,
    delta: &mut WorldDelta,
    entity_iri: &str,
    pred_iri: &str,
    new_object: Term,
) {
    let want_local = local_name(pred_iri);
    delta.quad_inserts.retain(|q| {
        !(term_iri(&q.s).as_deref() == Some(entity_iri)
            && (q.p.0 == pred_iri || local_name(&q.p.0) == want_local))
    });
    let subj = Term::NamedNode(NamedNode::new(entity_iri));
    for old_o in view.object_values(entity_iri, pred_iri) {
        let rm = Quad::triple(subj.clone(), NamedNode::new(pred_iri), old_o);
        if !delta.quad_deletes.contains(&rm) {
            delta.quad_deletes.push(rm);
        }
    }
    delta
        .quad_inserts
        .push(Quad::triple(subj, NamedNode::new(pred_iri), new_object));
}

fn current_scalar_for_threshold(
    view: &dyn WorldView,
    delta: &WorldDelta,
    entity_iri: &str,
    pred_iri: &str,
) -> Option<f64> {
    let want_local = local_name(pred_iri);
    for q in delta.quad_inserts.iter().rev() {
        if term_iri(&q.s).as_deref() == Some(entity_iri)
            && (q.p.0 == pred_iri || local_name(&q.p.0) == want_local)
        {
            if let Term::Literal(l) = &q.o {
                if let Ok(v) = l.lexical.parse::<f64>() {
                    return Some(v);
                }
            }
        }
    }
    view.object_values(entity_iri, pred_iri)
        .into_iter()
        .find_map(|t| match t {
            Term::Literal(l) => l.lexical.parse::<f64>().ok(),
            _ => None,
        })
}

fn resolve_threshold_target(prefixes: &PrefixMap, default_target: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "self"
        || (!trimmed.contains(':')
            && !trimmed.starts_with("urn:")
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://"))
    {
        default_target.to_string()
    } else {
        prefixes.expand(trimmed)
    }
}

fn resolve_pred_for_entity(
    prefixes: &PrefixMap,
    quads: &[Quad],
    entity_iri: &str,
    raw_pred: &str,
) -> String {
    let expanded = prefixes.expand(raw_pred);
    let want_local = local_name(raw_pred);
    for q in quads {
        if term_iri(&q.s).as_deref() == Some(entity_iri)
            && (q.p.0 == expanded || local_name(&q.p.0) == want_local)
        {
            return q.p.0.clone();
        }
    }
    if expanded.starts_with("http://")
        || expanded.starts_with("https://")
        || expanded.starts_with("urn:")
    {
        return expanded;
    }
    if let Some(idx) = entity_iri.rfind([':', '#', '/']) {
        return format!("{}{want_local}", &entity_iri[..=idx]);
    }
    expanded
}

fn resolve_value_for_entity(prefixes: &PrefixMap, entity_iri: &str, raw: &str) -> String {
    let expanded = prefixes.expand(raw);
    if expanded != raw {
        return expanded;
    }
    if let Some(idx) = entity_iri.rfind([':', '#', '/']) {
        return format!("{}{}", &entity_iri[..=idx], local_name(raw));
    }
    expanded
}

fn term_iri(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}

pub(crate) fn local_name(iri: &str) -> &str {
    match iri.rfind([':', '#', '/']) {
        Some(idx) => &iri[idx + 1..],
        None => iri,
    }
}

fn double_literal(value: f64) -> Literal {
    let lexical = if value == 0.0 {
        "0.0".to_string()
    } else if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    };
    Literal {
        lexical,
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    }
}
