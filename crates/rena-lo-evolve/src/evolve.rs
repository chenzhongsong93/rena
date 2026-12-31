//! `LoEvolveService` — 统一混合演化协调核（`POST /lo/evolve` · `#58, #59, #61` · `0 HashMap`）。

use crate::branch_store::{read_branch_meta, replaces_predicate_slot_quad};
use crate::clock::{
    clock_update_quads, double_lit, has_ambiguous_simultaneous, read_hybrid_clock,
    read_scheduled_events, scheduled_event_quads, sort_due_events,
};
use crate::evolve_helpers::{check_idempotency, json_term_to_rdf, sha256_req, validate_horizon};
use crate::evolve_mech_compiler::{
    compile_dynamics_checked, extract_mechanisms_from_epoch_quads, map_spi_dim_err,
};
use crate::refs_ops::parse_quad_inputs;
use crate::runtime::{DatasetRefResolver, LoRuntimeManager};
use crate::solver_registry::{SolverRegistry, SOLVER_ID_DISCRETE, SOLVER_ID_ODE_RK45};
use crate::world_bridge::LoSnapshotWorldView;
use rena_dynamics_ode::integrator::integrate_segment_with_cancel;
use rena_lo_engine::{
    CanonicalSnapshotView, LoAwakenService, RowSecurityEngine, SchemaEpochService,
};
use rena_lo_ledger::{EpochProposalService, LedgerRdfStore};
use rena_lo_spi::{
    lo_branch_graph_iri, lo_conflict_err, EvolveRequestDto, EvolveResponseDto, HybridHopSegmentDto,
    HybridTieBreakPolicy, LoError, LoRef, LoResult, LoSnapshotView, RefResolverReadPort,
    ScheduledActionPayload, UnifiedScheduledEvent, LO_SYS_REPLACES_PREDICATE_SLOT,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, PrincipalMarkings, RlsPrincipalTier};
use rena_world_kernel::auth_lattice::AuthLatticePolicy;
use rena_world_spi::{ContinuousSnapshot, IntegrationBudget, IntegratorKind, WorldView};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// 统一纯同步演化协调服务（供 `rena-plugin-lo` 与 `rena-plugin-causal` 共同调用）。
pub struct LoEvolveService {
    pub epoch_service: Arc<SchemaEpochService>,
    pub awaken_service: Arc<LoAwakenService>,
    pub rls_engine: Arc<RowSecurityEngine>,
    pub solver_registry: Arc<SolverRegistry>,
    pub runtime_manager: Arc<LoRuntimeManager>,
    pub ledger_store: Arc<LedgerRdfStore>,
    pub proposal_service: Arc<EpochProposalService>,
    pub(crate) auth_policies: RwLock<BTreeMap<String, AuthLatticePolicy>>,
}

impl LoEvolveService {
    pub fn new(
        epoch_service: Arc<SchemaEpochService>,
        awaken_service: Arc<LoAwakenService>,
        rls_engine: Arc<RowSecurityEngine>,
        solver_registry: Arc<SolverRegistry>,
        runtime_manager: Arc<LoRuntimeManager>,
    ) -> Self {
        let ledger_store = Arc::new(LedgerRdfStore::new());
        let proposal_service = Arc::new(EpochProposalService::new(
            Arc::clone(&epoch_service),
            Arc::clone(&ledger_store),
            Arc::clone(&rls_engine),
        ));
        Self {
            epoch_service,
            awaken_service,
            rls_engine,
            solver_registry,
            runtime_manager,
            ledger_store,
            proposal_service,
            auth_policies: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn evict_dataset(&self, ds_name: &str) {
        self.runtime_manager.evict_dataset(ds_name);
        self.ledger_store.evict_dataset(ds_name);
        self.proposal_service.evict_dataset(ds_name);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_evolve<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        incarnation: usize,
        dataset_name: &str,
        caller: &PrincipalMarkings,
        caller_is_human_exempt: bool,
        req: &EvolveRequestDto,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<EvolveResponseDto> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(LoError::Cancelled);
        }
        validate_horizon(req, &self.solver_registry)?;

        let target_ref = req
            .target_ref
            .clone()
            .unwrap_or(LoRef::Canonical { generations: None });
        if !req.dry_run
            && matches!(target_ref, LoRef::Canonical { .. })
            && !caller_is_human_exempt
            && caller.tier != RlsPrincipalTier::SystemAdmin
        {
            return Err(LoError::Structured {
                status: 403,
                code: "forbidden_canonical_write".into(),
                message: "AutonomousAgent cannot commit /lo/evolve directly to canonical".into(),
                details: serde_json::json!({ "pointer": "/ref/kind" }),
            });
        }

        let rt = self.runtime_manager.resolve(dataset_name, incarnation)?;
        let req_digest = sha256_req(req);
        if let Some(ref key) = req.idempotency_key {
            if let LoRef::Branch { name, .. } = &target_ref {
                let snap = dataset
                    .default_graph()
                    .map_err(|e| LoError::Storage(e.to_string()))?;
                if let Some(prev) =
                    check_idempotency(&snap, &lo_branch_graph_iri(name), key, &req_digest)?
                {
                    return Ok(prev);
                }
            }
        }

        let snap_pre = dataset
            .default_graph()
            .map_err(|e| LoError::Storage(e.to_string()))?;
        let pre_branch_meta = if let LoRef::Branch { name, .. } = &target_ref {
            let meta = read_branch_meta(&snap_pre, name)?
                .ok_or_else(|| LoError::NotFound(format!("branch '{name}' not found")))?;
            if let Some(ref parent) = meta.parent_branch {
                if read_branch_meta(&snap_pre, parent)?.is_none() {
                    return Err(lo_conflict_err(
                        "branch_parent_drifted",
                        format!("parent branch '{parent}' is missing"),
                        "/ref/parent_branch",
                    ));
                }
            }
            if !meta.isolate_base && !rt.has_live_pin(name) {
                let can_view = CanonicalSnapshotView::capture(
                    dataset,
                    dataset_name,
                    incarnation,
                    0,
                    None,
                    None,
                )?;
                let live_base = can_view.effective_state_generation();
                if live_base > meta.base_state_gen && !req.dry_run {
                    return Err(lo_conflict_err(
                        "branch_base_drifted",
                        format!(
                            "branch '{name}' base_state_gen ({}) drifted behind live canonical ({live_base}); rebase or re-fork required",
                            meta.base_state_gen
                        ),
                        "/ref/base_state_gen",
                    ));
                }
            }
            Some(meta)
        } else {
            None
        };
        drop(snap_pre);

        let resolver = DatasetRefResolver {
            dataset,
            runtime: &rt,
            dataset_incarnation: incarnation,
            default_cursor: 0,
        };
        let view = resolver.resolve_read(dataset_name, &target_ref, None, None, None)?;
        let active_epoch = view.active_epoch();
        let epoch_entry = if active_epoch > 0 {
            self.epoch_service
                .active_epoch(dataset, incarnation, dataset_name)?
        } else {
            None
        };
        let mechs = match &epoch_entry {
            Some(e) => extract_mechanisms_from_epoch_quads(&e.raw_quads)?,
            None => Default::default(),
        };
        let default_unit = mechs
            .bundle
            .as_ref()
            .map(|b| b.clock.time_unit.as_str())
            .unwrap_or("day");
        let initial_clock = read_hybrid_clock(view.as_ref(), default_unit);
        let mut cur_clock = initial_clock.clone();
        cur_clock
            .validate_and_normalize()
            .map_err(lo_bad_req_wrap)?;
        let t_end = cur_clock.sim_time + req.horizon.advance_sim_time;

        let mut events = read_scheduled_events(view.as_ref());
        for ev in &req.schedule_events {
            events.insert(ev.event_id.clone(), ev.clone());
        }

        let mut scalar_overrides: BTreeMap<(String, String), f64> = BTreeMap::new();
        let mut property_overrides: Vec<(String, String, Term)> = Vec::new();
        let mut threshold_states = BTreeMap::new();
        let mut segments = Vec::new();
        let mut ambiguous_detected = false;

        let ref_label = match &target_ref {
            LoRef::Branch { name, .. } => name.as_str(),
            LoRef::Overlay { id } => id.as_str(),
            LoRef::Canonical { .. } => "canonical",
        };
        let (compiled_dyn, tracked_keys) = if let Some(ref bundle) = mechs.bundle {
            let world = LoSnapshotWorldView::from_snapshot(
                dataset_name,
                ref_label,
                cur_clock.sim_time,
                Some(Arc::clone(bundle)),
                view.as_ref(),
                &scalar_overrides,
                &threshold_states,
            );
            compile_dynamics_checked(&world, bundle)?
        } else {
            (None, Vec::new())
        };

        let mut hop = 0usize;
        while hop < req.horizon.max_hybrid_hops {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(LoError::Cancelled);
            }
            let next_ev_time = events
                .values()
                .filter(|e| !e.cancelled)
                .filter_map(|e| e.due_sim_time)
                .filter(|&t| t >= cur_clock.sim_time - 1e-12 && t <= t_end + 1e-12)
                .fold(f64::INFINITY, f64::min);
            let next_comm = req
                .horizon
                .comm_dt
                .map(|c| cur_clock.sim_time + c)
                .unwrap_or(f64::INFINITY);
            let t_sync = t_end.min(next_comm).min(next_ev_time);
            let seg_start = cur_clock.clone();
            let mut substeps_taken = 0usize;
            let mut triggered_ids = Vec::new();

            if t_sync > cur_clock.sim_time + 1e-12
                && req.horizon.ode_solver_id != SOLVER_ID_DISCRETE
            {
                if let Some(ref dyn_sys) = compiled_dyn {
                    let world = LoSnapshotWorldView::from_snapshot(
                        dataset_name,
                        "evolve",
                        cur_clock.sim_time,
                        mechs.bundle.clone(),
                        view.as_ref(),
                        &scalar_overrides,
                        &threshold_states,
                    );
                    let snap_c: ContinuousSnapshot = world.continuous_snapshot(&tracked_keys);
                    let integrator = if req.horizon.ode_solver_id == SOLVER_ID_ODE_RK45 {
                        IntegratorKind::Rk45
                    } else {
                        IntegratorKind::Rk4
                    };
                    let budget = IntegrationBudget {
                        dt: req.horizon.integration_dt,
                        max_substeps: req.horizon.max_substeps,
                        root_tol: req.horizon.root_tol,
                        boundary_id: format!("lo-evolve-{hop}"),
                        integrator,
                        rtol: None,
                        atol: None,
                        min_dt: None,
                        max_dt: None,
                    };
                    let seg = integrate_segment_with_cancel(
                        dyn_sys,
                        &snap_c,
                        t_sync - cur_clock.sim_time,
                        &budget,
                        cancel,
                    )
                    .map_err(map_spi_dim_err)?;
                    substeps_taken = seg.substeps_taken;
                    cur_clock.sim_time = seg.end_time;
                    threshold_states = seg.threshold_states;
                    for (sk, val) in seg.stocks {
                        scalar_overrides.insert((sk.entity, sk.property), val);
                    }
                    for tr in seg.triggered {
                        triggered_ids.push(tr.rule_id);
                    }
                } else {
                    cur_clock.sim_time = t_sync;
                }
            } else if t_sync > cur_clock.sim_time + 1e-12 {
                cur_clock.sim_time = t_sync;
            }

            let mut due: Vec<UnifiedScheduledEvent> = events
                .values()
                .filter(|e| !e.cancelled)
                .filter(|e| match e.due_sim_time {
                    Some(t) => t <= cur_clock.sim_time + 1e-12,
                    None => e.due_tick.is_none_or(|tk| tk <= cur_clock.tick),
                })
                .cloned()
                .collect();
            if has_ambiguous_simultaneous(&due) {
                ambiguous_detected = true;
                if !req.dry_run
                    && req.horizon.tie_break == HybridTieBreakPolicy::FailOnAmbiguousSimultaneous
                {
                    return Err(lo_conflict_err(
                        "ambiguous_simultaneous_events",
                        "simultaneous non-commuting events require explicit tie-break policy",
                        "/horizon/tie_break",
                    ));
                }
            }
            sort_due_events(&mut due, req.horizon.tie_break);

            let mut exec_ids = Vec::new();
            let mut cancel_ids = Vec::new();
            for ev in due {
                if events.get(&ev.event_id).is_some_and(|e| e.cancelled) {
                    continue;
                }
                if cur_clock.tick >= initial_clock.tick + req.horizon.max_ticks {
                    break;
                }
                match &ev.payload {
                    ScheduledActionPayload::CancelScheduledEvent {
                        target_event_id, ..
                    } => {
                        if let Some(t) = events.get_mut(target_event_id) {
                            t.cancelled = true;
                        }
                        cancel_ids.push(target_event_id.clone());
                    }
                    ScheduledActionPayload::AdjustScalarStock {
                        entity_iri,
                        property_iri,
                        delta,
                        ..
                    } => {
                        if !delta.is_finite() {
                            return Err(rena_lo_spi::lo_bad_req(
                                "/schedule_events/payload/delta",
                                "non_finite_delta",
                                "AdjustScalarStock delta must be finite",
                                "finite f64",
                            ));
                        }
                        let base_val = scalar_overrides
                            .get(&(entity_iri.clone(), property_iri.clone()))
                            .copied()
                            .or_else(|| {
                                let w = LoSnapshotWorldView::from_snapshot(
                                    dataset_name,
                                    "evolve",
                                    cur_clock.sim_time,
                                    None,
                                    view.as_ref(),
                                    &scalar_overrides,
                                    &threshold_states,
                                );
                                w.lookup_scalar(entity_iri, property_iri)
                            })
                            .unwrap_or(0.0);
                        scalar_overrides
                            .insert((entity_iri.clone(), property_iri.clone()), base_val + delta);
                    }
                    ScheduledActionPayload::SetProperty {
                        entity_iri,
                        property_iri,
                        value,
                    } => {
                        property_overrides.push((
                            entity_iri.clone(),
                            property_iri.clone(),
                            json_term_to_rdf(value)?,
                        ));
                    }
                    ScheduledActionPayload::InvokeActionSchema { .. } => {}
                }
                if let Some(done) = events.get_mut(&ev.event_id) {
                    done.cancelled = true;
                }
                cur_clock.tick += 1;
                exec_ids.push(ev.event_id);
            }

            if !exec_ids.is_empty()
                || !triggered_ids.is_empty()
                || seg_start.sim_time < cur_clock.sim_time
            {
                if exec_ids.is_empty() && !triggered_ids.is_empty() {
                    cur_clock.tick += 1;
                }
                segments.push(HybridHopSegmentDto {
                    hop_index: hop,
                    start_clock: seg_start,
                    end_clock: cur_clock.clone(),
                    solver_id: req.horizon.ode_solver_id.clone(),
                    substeps_taken,
                    triggered_thresholds: triggered_ids,
                    executed_event_ids: exec_ids,
                    cancelled_event_ids: cancel_ids,
                });
            }
            hop += 1;
            let more_due = events
                .values()
                .any(|e| !e.cancelled && e.due_sim_time.is_some_and(|t| t <= t_end + 1e-12));
            if cur_clock.sim_time >= t_end - 1e-12 && !more_due {
                break;
            }
        }

        let mut tracked_stocks_final = BTreeMap::new();
        for ((ent, prop), val) in &scalar_overrides {
            if !rena_world_spi::is_sys_delay_entity(ent) {
                tracked_stocks_final.insert(format!("{ent}|{prop}"), *val);
            }
        }
        let mut resp = EvolveResponseDto {
            dataset: dataset_name.to_string(),
            resolved_ref: target_ref.clone(),
            schema_epoch: active_epoch,
            dry_run: req.dry_run,
            committed: false,
            feasible: true,
            initial_clock,
            final_clock: cur_clock.clone(),
            state_generation: view.effective_state_generation(),
            etag: None,
            segments,
            tracked_stocks_final,
            prediction_receipt_ids: Vec::new(),
            ambiguous_simultaneous_detected: ambiguous_detected,
        };
        drop(view);

        if req.dry_run {
            return Ok(resp);
        }

        let _gate = rt.write_gate.acquire_wait(Duration::from_secs(5), cancel)?;
        let init_adds = parse_quad_inputs(&req.initial_adds, None, "/initial_adds")?;
        let is_branch = matches!(target_ref, LoRef::Branch { .. });
        let mut tx_adds = init_adds;
        let mut slot_keys: BTreeSet<(Term, NamedNode)> = BTreeSet::new();

        for ((ent, prop), val) in &scalar_overrides {
            let s = Term::NamedNode(NamedNode::new(ent));
            let p = NamedNode::new(prop);
            slot_keys.insert((s.clone(), p.clone()));
            if is_branch {
                tx_adds.push(replaces_predicate_slot_quad(s.clone(), p.clone()));
            }
            tx_adds.push(Quad::triple(s, p, double_lit(*val)));
        }
        for (ent, prop, obj) in &property_overrides {
            let s = Term::NamedNode(NamedNode::new(ent));
            let p = NamedNode::new(prop);
            slot_keys.insert((s.clone(), p.clone()));
            if is_branch {
                tx_adds.push(replaces_predicate_slot_quad(s.clone(), p.clone()));
            }
            tx_adds.push(Quad::triple(s, p, obj.clone()));
        }
        for q in clock_update_quads(&cur_clock) {
            if q.p.0 == LO_SYS_REPLACES_PREDICATE_SLOT {
                if let (Term::Triple(tt), _) | (_, Term::Triple(tt)) = (&q.o, &q.s) {
                    slot_keys.insert((tt.s().clone(), tt.p.clone()));
                }
                if is_branch {
                    tx_adds.push(q);
                }
            } else {
                tx_adds.push(q);
            }
        }
        for ev in events.values() {
            for q in scheduled_event_quads(ev)? {
                if q.p.0 == LO_SYS_REPLACES_PREDICATE_SLOT {
                    if let (Term::Triple(tt), _) | (_, Term::Triple(tt)) = (&q.o, &q.s) {
                        slot_keys.insert((tt.s().clone(), tt.p.clone()));
                    }
                    if is_branch {
                        tx_adds.push(q);
                    }
                } else {
                    tx_adds.push(q);
                }
            }
        }
        let slot_vec: Vec<(Term, NamedNode)> = slot_keys.into_iter().collect();
        let feed_emitted = crate::evolve_helpers::commit_evolve_tx_and_receipts(
            dataset,
            &rt,
            &self.ledger_store,
            incarnation,
            dataset_name,
            &target_ref,
            active_epoch,
            cur_clock.tick,
            &cur_clock.time_unit,
            req,
            &req_digest,
            pre_branch_meta.as_ref(),
            &mut tx_adds,
            &slot_vec,
            &mut resp,
        )?;
        if let Some(&last_fg) = feed_emitted.last() {
            rt.advance_feed_high_water(last_fg);
        }
        Ok(resp)
    }
}

fn lo_bad_req_wrap(msg: String) -> LoError {
    rena_lo_spi::lo_bad_req("/clock", "non_finite_sim_time", msg, "valid HybridTime")
}
