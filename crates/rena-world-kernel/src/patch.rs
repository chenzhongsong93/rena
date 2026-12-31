use crate::pipeline::{build_segment_delta, local_name, WorldKernel};
use rena_rdf::term::Term;
use rena_world_spi::{
    BranchId, CommitReceipt, CommittedEvent, DimensionVector, HeadDigest, IntegrationBudget,
    InvariantCheck, MechanismBundle, MechanismPatch, PatchTrajectoryDiff, PatchValidationReport,
    PrefixMap, ScratchWorld, SpiError, SpiResult, StepContext, StepReceiptMeta, WorldDelta,
    WorldId, WorldView,
};
use std::collections::BTreeMap;

/// Configuration driving Tier-2 `MechanismPatch` 3-stage isolated sandbox validation.
#[derive(Debug, Clone)]
pub struct PatchProbeConfig {
    pub probe_horizon: f64,
    pub standard_dt: f64,
    pub stress_dt: f64,
    pub max_substeps: usize,
    pub max_magnitude: f64,
    pub invariants: Vec<InvariantCheck>,
}

impl Default for PatchProbeConfig {
    fn default() -> Self {
        Self {
            probe_horizon: 5.0,
            standard_dt: 0.1,
            stress_dt: 0.5,
            max_substeps: 10_000,
            max_magnitude: 1e12,
            invariants: Vec::new(),
        }
    }
}

impl WorldKernel {
    /// Runs three-stage isolated validation on a proposed Tier-2 `MechanismPatch`:
    /// 1) Static syntax, action schema & open-dimension algebraic closure check.
    /// 2) Extreme-step ODE numerical stability probe (NaN / Inf / div-zero / blowup).
    /// 3) Author core invariant regression + before/after trajectory diff.
    ///
    /// Never mutates the authoritative store branch.
    pub fn validate_mechanism_patch(
        &self,
        world: &WorldId,
        branch: &BranchId,
        patch: &MechanismPatch,
        config: &PatchProbeConfig,
    ) -> SpiResult<PatchValidationReport> {
        self.validate_mechanism_patch_with_delta(world, branch, None, patch, config)
    }

    /// Runs three-stage isolated validation on a proposed Tier-2 `MechanismPatch`
    /// optionally preceded by non-mechanism `pre_delta` graph/scalar mutations.
    pub fn validate_mechanism_patch_with_delta(
        &self,
        world: &WorldId,
        branch: &BranchId,
        pre_delta: Option<&WorldDelta>,
        patch: &MechanismPatch,
        config: &PatchProbeConfig,
    ) -> SpiResult<PatchValidationReport> {
        let view = self.store.snapshot(world, branch)?;
        let Some(base_bundle) = view.mechanisms().cloned() else {
            return Ok(PatchValidationReport {
                patch_id: patch.patch_id.clone(),
                accepted: false,
                diagnostics: vec!["world has no MechanismBundle attached".into()],
                trajectory_diff: None,
            });
        };

        let mut diagnostics = Vec::new();
        let static_report = self.grounder.validate_patch(view.as_ref(), patch)?;
        if !static_report.accepted {
            diagnostics.extend(static_report.diagnostics);
        }

        let merged = merge_bundle(&base_bundle, patch, &mut diagnostics);
        for item in
            self.dynamics
                .validate_calibrated_upgrade(&base_bundle, &merged, view.prefixes())?
        {
            diagnostics.push(format!(
                "[{}] {} ({})",
                item.code, item.human_message, item.repair_hint
            ));
        }
        let mut baseline_scratch = self.store.fork_scratch(view.as_ref())?;
        let mut patched_scratch = self.store.fork_scratch(view.as_ref())?;
        if let Some(pd) = pre_delta {
            let mut fact_only = pd.clone();
            fact_only.updated_mechanisms = None;
            baseline_scratch.apply_delta(&fact_only)?;
            patched_scratch.apply_delta(&fact_only)?;
        }
        patched_scratch.apply_delta(&WorldDelta {
            world_id: world.clone(),
            branch_id: branch.clone(),
            updated_mechanisms: Some(merged.clone()),
            ..WorldDelta::default()
        })?;

        // Stage 1: compile patched dynamics against live view (validates open dimensions & bindings).
        if let Err(err) = self.dynamics.compile_from_view(
            patched_scratch.view(),
            &merged.flow_templates,
            &merged.threshold_rules,
        ) {
            diagnostics.push(format!("stage1 static/dimension compile failed: {err}"));
            return Ok(PatchValidationReport {
                patch_id: patch.patch_id.clone(),
                accepted: false,
                diagnostics,
                trajectory_diff: None,
            });
        }

        // Stage 2: extreme-step numerical stability probe (standard_dt and stress_dt).
        for (label, dt) in [
            ("standard_dt", config.standard_dt),
            ("stress_dt", config.stress_dt),
        ] {
            let mut probe = patched_scratch.clone_box();
            if let Err(err) = self.roll_scratch(
                probe.as_mut(),
                &merged,
                config.probe_horizon,
                dt,
                config.max_substeps,
                config.max_magnitude,
            ) {
                diagnostics.push(format!(
                    "stage2 stability probe ({label}={dt}) failed: {err}"
                ));
            }
        }

        if !diagnostics.is_empty() {
            return Ok(PatchValidationReport {
                patch_id: patch.patch_id.clone(),
                accepted: false,
                diagnostics,
                trajectory_diff: None,
            });
        }

        // Stage 3: author red-line invariant regression & baseline vs patched trajectory diff.
        let mut base_run = baseline_scratch;
        let base_has_qual = base_bundle.flow_templates.iter().any(|f| {
            matches!(
                f.equation_spec,
                Some(rena_world_spi::EquationSpec::Qualitative { .. })
            )
        }) || base_bundle.aux_formulas.iter().any(|a| {
            matches!(
                a.equation_spec,
                Some(rena_world_spi::EquationSpec::Qualitative { .. })
            )
        });
        let base_events = if base_has_qual {
            Vec::new()
        } else {
            self.roll_scratch(
                base_run.as_mut(),
                &base_bundle,
                config.probe_horizon,
                config.standard_dt,
                config.max_substeps,
                config.max_magnitude,
            )
            .map_err(|e| SpiError::Storage(format!("baseline probe failed: {e}")))?
        };
        let patched_events = self.roll_scratch(
            patched_scratch.as_mut(),
            &merged,
            config.probe_horizon,
            config.standard_dt,
            config.max_substeps,
            config.max_magnitude,
        )?;

        for inv in &config.invariants {
            if let Err(reason) = check_invariant(patched_scratch.view(), inv) {
                diagnostics.push(format!("stage3 invariant '{}' violated: {reason}", inv.id));
            }
        }

        let trajectory_diff = Some(PatchTrajectoryDiff {
            baseline_final: collect_scalar_summary(base_run.view()),
            patched_final: collect_scalar_summary(patched_scratch.view()),
            baseline_events: base_events,
            patched_events,
        });

        Ok(PatchValidationReport {
            patch_id: patch.patch_id.clone(),
            accepted: diagnostics.is_empty(),
            diagnostics,
            trajectory_diff,
        })
    }

    /// Validates and atomically promotes a Tier-2 `MechanismPatch` via hooks & CAS.
    pub fn promote_mechanism_patch(
        &self,
        world: &WorldId,
        branch: &BranchId,
        patch: &MechanismPatch,
        config: &PatchProbeConfig,
        operation_id: impl Into<String>,
        actor: Option<String>,
    ) -> SpiResult<(PatchValidationReport, CommitReceipt)> {
        let view = self.store.snapshot(world, branch)?;
        let expected_head = view.head_digest().clone();
        let base_delta = WorldDelta {
            world_id: world.clone(),
            branch_id: branch.clone(),
            ..WorldDelta::default()
        };
        let (report_opt, receipt) = self.promote_evolution_step(
            world,
            branch,
            &expected_head,
            base_delta,
            Some(patch),
            config,
            operation_id,
            actor,
        )?;
        Ok((
            report_opt.expect("Some(patch) yields Some(PatchValidationReport)"),
            receipt,
        ))
    }

    /// Validates and prepares an optional `MechanismPatch` + `base_delta` through hooks
    /// without committing, returning `(report_opt, delta, receipt_meta, intent_record)`.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_evolution_step_delta(
        &self,
        world: &WorldId,
        branch: &BranchId,
        expected_head: &HeadDigest,
        mut base_delta: WorldDelta,
        patch: Option<&MechanismPatch>,
        config: &PatchProbeConfig,
        operation_id: impl Into<String>,
        actor: Option<String>,
    ) -> SpiResult<(
        Option<PatchValidationReport>,
        WorldDelta,
        StepReceiptMeta,
        rena_world_spi::IntentRecord,
    )> {
        let op_id = operation_id.into();
        let view = self.store.snapshot(world, branch)?;
        if view.head_digest() != expected_head {
            return Err(SpiError::CasConflict {
                expected: expected_head.clone(),
                actual: view.head_digest().clone(),
            });
        }

        let report_opt = if let Some(p) = patch {
            let report = self.validate_mechanism_patch_with_delta(
                world,
                branch,
                Some(&base_delta),
                p,
                config,
            )?;
            if !report.accepted {
                return Err(SpiError::AdmissionDenied(format!(
                    "mechanism patch '{}' rejected: {}",
                    p.patch_id,
                    report.diagnostics.join("; ")
                )));
            }
            let base_bundle = view
                .mechanisms()
                .cloned()
                .ok_or_else(|| SpiError::NotFound("world has no MechanismBundle".into()))?;
            let mut ignored = Vec::new();
            let merged = merge_bundle(&base_bundle, p, &mut ignored);
            let inferred = self
                .dynamics
                .derive_schema_inferred(&merged, view.prefixes())?;
            base_delta.updated_mechanisms = Some(merged);
            base_delta.schema_inferred_quads = Some(inferred);
            let existing_ids: std::collections::BTreeSet<String> =
                view.events().into_iter().map(|e| e.event_id).collect();
            let event_id = rena_world_spi::allocate_unique_event_id(
                &format!("patch:{}", p.patch_id),
                &existing_ids,
            );
            base_delta.events.push(CommittedEvent {
                event_id,
                kind: "mechanism:PatchPromoted".into(),
                time: view.current_time(),
                target_entity: format!("urn:rena:world:{world}:schema"),
                cause_ref: actor.clone(),
                summary: format!("Promoted Tier-2 MechanismPatch '{}'", p.patch_id),
                head_digest: String::new(),
                ..CommittedEvent::default()
            });
            Some(report)
        } else {
            None
        };

        let ctx = StepContext {
            world_id: world.clone(),
            branch_id: branch.clone(),
            expected_head: expected_head.clone(),
            actor: actor.clone(),
            operation_id: op_id.clone(),
            caller: crate::hooks::current_active_caller(),
        };
        self.run_before_hooks(&ctx)?;
        self.run_after_hooks(&ctx, &base_delta)?;

        let cause = match patch {
            Some(p) => format!("promote_patch:{}", p.patch_id),
            None => "evolution_mutate".into(),
        };
        let kind = match patch {
            Some(p) => rena_world_spi::IntentKind::PatchPromote { patch: p.clone() },
            None => rena_world_spi::IntentKind::Mutate {
                deletes: base_delta
                    .quad_deletes
                    .iter()
                    .map(rena_world_spi::IntentQuad::from_quad)
                    .collect(),
                inserts: base_delta
                    .quad_inserts
                    .iter()
                    .map(rena_world_spi::IntentQuad::from_quad)
                    .collect(),
                cognition_adds: base_delta.cognition_adds.clone(),
            },
        };
        let mut intent = rena_world_spi::IntentRecord::new(0, &op_id, actor.clone(), &cause, kind);
        intent.reveal_cursor = base_delta.reveal_cursor;
        let receipt_meta = StepReceiptMeta {
            operation_id: op_id,
            actor,
            cause,
        };
        Ok((report_opt, base_delta, receipt_meta, intent))
    }

    /// Atomically validates an optional `MechanismPatch` combined with entity/epistemic `base_delta`
    /// and commits both in a single CAS transaction guarded by `expected_head`.
    #[allow(clippy::too_many_arguments)]
    pub fn promote_evolution_step(
        &self,
        world: &WorldId,
        branch: &BranchId,
        expected_head: &HeadDigest,
        base_delta: WorldDelta,
        patch: Option<&MechanismPatch>,
        config: &PatchProbeConfig,
        operation_id: impl Into<String>,
        actor: Option<String>,
    ) -> SpiResult<(Option<PatchValidationReport>, CommitReceipt)> {
        let (report_opt, prepared_delta, receipt_meta, intent) = self
            .prepare_evolution_step_delta(
                world,
                branch,
                expected_head,
                base_delta,
                patch,
                config,
                operation_id,
                actor,
            )?;
        let envelope =
            rena_world_spi::WorldCommitEnvelope::from_delta(prepared_delta, receipt_meta)
                .with_intent(intent);
        let receipt = self.store.commit_envelope(expected_head, &envelope)?;
        Ok((report_opt, receipt))
    }

    fn roll_scratch(
        &self,
        scratch: &mut dyn ScratchWorld,
        bundle: &MechanismBundle,
        horizon: f64,
        dt: f64,
        max_substeps: usize,
        max_magnitude: f64,
    ) -> SpiResult<Vec<String>> {
        let mut remaining = horizon.max(0.0);
        let mut events = Vec::new();
        let mut budget = IntegrationBudget {
            dt,
            max_substeps,
            root_tol: 1e-7,
            boundary_id: "patch-probe".into(),
            ..IntegrationBudget::default()
        };

        for hop in 0..64usize {
            if remaining <= 1e-11 && hop > 0 {
                break;
            }
            let view = scratch.view();
            let compiled = self.dynamics.compile_from_view(
                view,
                &bundle.flow_templates,
                &bundle.threshold_rules,
            )?;
            let snap = view.continuous_snapshot(&compiled.stock_keys);
            budget.boundary_id = format!("patch-probe-{hop}");
            let seg = self
                .dynamics
                .integrate_until(&compiled, &snap, remaining, &budget)?;
            for val in seg.stocks.values() {
                if !val.is_finite() || val.abs() > max_magnitude {
                    return Err(SpiError::NonFiniteNumber(format!(
                        "probe magnitude overflow ({val}) beyond {max_magnitude}"
                    )));
                }
            }
            for trig in &seg.triggered {
                events.push(trig.emit_event.clone());
            }
            let delta = build_segment_delta(view, &seg, &compiled.stock_keys)?;
            let elapsed = (seg.end_time - seg.start_time).max(0.0);
            scratch.apply_delta(&delta)?;
            remaining = (remaining - elapsed).max(0.0);
            if remaining <= 1e-11 || elapsed <= 1e-12 {
                break;
            }
        }
        Ok(events)
    }
}

pub(crate) fn merge_bundle(
    base: &MechanismBundle,
    patch: &MechanismPatch,
    diagnostics: &mut Vec<String>,
) -> MechanismBundle {
    let mut out = base.clone();
    for dim in &patch.added_dimensions {
        let trimmed = dim.trim();
        if trimmed.is_empty() {
            diagnostics.push("added_dimensions contains blank entry".into());
        } else if !out.dimensions.base.iter().any(|d| d == trimmed) {
            out.dimensions.base.push(trimmed.to_string());
        }
    }
    for (prop, unit) in &patch.added_property_units {
        if let Err(e) = DimensionVector::parse(unit) {
            diagnostics.push(format!(
                "added_property_units '{prop}' invalid '{unit}': {e}"
            ));
            continue;
        }
        if let Some(prev) = out.dimensions.property_units.get(prop) {
            if prev != unit {
                diagnostics.push(format!(
                    "conflicting unit for property '{prop}': existing '{prev}' vs patch '{unit}'"
                ));
            }
        } else {
            out.dimensions
                .property_units
                .insert(prop.clone(), unit.clone());
        }
    }
    for f in &patch.added_flows {
        if out.flow_templates.iter().any(|e| e.id == f.id) {
            diagnostics.push(format!("duplicate flow id '{}' in patch", f.id));
        } else {
            out.flow_templates.push(f.clone());
        }
    }
    for r in &patch.added_thresholds {
        if out.threshold_rules.iter().any(|e| e.id == r.id) {
            diagnostics.push(format!("duplicate threshold id '{}' in patch", r.id));
        } else {
            out.threshold_rules.push(r.clone());
        }
    }
    for a in &patch.added_actions {
        if out.action_schemas.iter().any(|e| e.id == a.id) {
            diagnostics.push(format!("duplicate action id '{}' in patch", a.id));
        } else {
            out.action_schemas.push(a.clone());
        }
    }
    for uf in &patch.upgraded_flows {
        if let Some(slot) = out.flow_templates.iter_mut().find(|e| e.id == uf.id) {
            *slot = uf.clone();
        } else {
            diagnostics.push(format!(
                "upgraded_flows references unknown flow id '{}'",
                uf.id
            ));
        }
    }
    for ua in &patch.upgraded_aux_formulas {
        if let Some(slot) = out.aux_formulas.iter_mut().find(|e| e.id == ua.id) {
            *slot = ua.clone();
        } else {
            diagnostics.push(format!(
                "upgraded_aux_formulas references unknown aux id '{}'",
                ua.id
            ));
        }
    }
    out
}

fn collect_scalar_summary(view: &dyn WorldView) -> BTreeMap<String, f64> {
    let prefixes = view.prefixes();
    let mut out = BTreeMap::new();
    for q in view.state_quads() {
        if let (Term::NamedNode(s), Term::Literal(lit)) = (&q.s, &q.o) {
            if let Ok(v) = lit.lexical.parse::<f64>() {
                let key = format!("{}.{}", prefixes.compact(&s.0), local_name(&q.p.0));
                out.insert(key, v);
            }
        }
    }
    out
}

fn check_invariant(view: &dyn WorldView, inv: &InvariantCheck) -> Result<(), String> {
    let prefixes = view.prefixes();
    let cond = inv.condition.trim();
    let (lhs_raw, op, rhs_raw) = split_cmp(cond).ok_or_else(|| format!("bad cmp '{cond}'"))?;
    let rhs: f64 = rhs_raw
        .trim()
        .parse()
        .map_err(|_| format!("non-numeric invariant rhs '{rhs_raw}'"))?;
    let prop_name = lhs_raw
        .split('.')
        .next_back()
        .unwrap_or(lhs_raw)
        .trim()
        .to_string();

    for ent in view.entities_of_type(&inv.entity_type) {
        let mut found = None;
        for q in view.state_quads() {
            if let Term::NamedNode(s) = &q.s {
                if s.0 == ent && local_name(&q.p.0) == local_name(&prop_name) {
                    if let Term::Literal(lit) = &q.o {
                        found = lit.lexical.parse::<f64>().ok();
                    }
                }
            }
        }
        let val = found.ok_or_else(|| {
            format!(
                "entity '{}' missing numeric property '{prop_name}'",
                PrefixMap::compact(prefixes, &ent)
            )
        })?;
        let holds = match op {
            ">=" => val >= rhs - 1e-12,
            "<=" => val <= rhs + 1e-12,
            ">" => val > rhs,
            "<" => val < rhs,
            "==" => (val - rhs).abs() <= 1e-9,
            "!=" => (val - rhs).abs() > 1e-9,
            _ => false,
        };
        if !holds {
            return Err(format!(
                "{}.{prop_name}={val} failed {op} {rhs}",
                prefixes.compact(&ent)
            ));
        }
    }
    Ok(())
}

fn split_cmp(s: &str) -> Option<(&str, &str, &str)> {
    for op in [">=", "<=", "==", "!=", ">", "<"] {
        if let Some(i) = s.find(op) {
            return Some((&s[..i], op, &s[i + op.len()..]));
        }
    }
    None
}
