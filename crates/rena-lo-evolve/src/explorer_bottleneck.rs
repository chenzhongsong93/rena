//! `rena-explorer/1` 出站瓶颈割集提取器（Mandatory Marking RLS 事前投影、真实定时事件/延迟流接线、零噪声污染）。

use crate::clock::{read_hybrid_clock, read_scheduled_events};
use crate::evolve::LoEvolveService;
use crate::evolve_mech_compiler::extract_mechanisms_from_epoch_quads;
use crate::resolver::{DatasetRefResolver, RlsDatasetRefResolver};
use crate::world_bridge::LoSnapshotWorldView;
use rena_lo_ops::CompiledLoSnapshotFilter;
use rena_lo_spi::explorer::{
    BottleneckRequestDto, CutScopeBound, ExplorerOutboundPacket, MinimalityGuarantee,
    EXPLORER_PROTOCOL_V1,
};
use rena_lo_spi::{
    LoError, LoRef, LoResult, LoSnapshotView, RefResolverReadPort, ScheduledActionPayload,
};
use rena_lo_verify::extract_dependency_graph_from_quads;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, PrincipalMarkings};
use rena_world_planner::explorer_helpers::{
    auto_extract_active_candidates, build_invariant_ctx_from_snapshot, candidate_to_atom,
    eval_goal_on_quads, to_cut_atom_dto, SemanticConstraintOracle, SnapshotInvariantExtras,
};
use rena_world_planner::hypergraph_cut::{
    build_world_hypergraph, compute_dominator_cut, expand_iri_strict, BottleneckAtomKey,
    BottleneckCutBudget, DominatorCutOutcome, RigidityTier,
};
use rena_world_planner::mus_quickxplain::{extract_deterministic_mus, MusSearchVerdict};
use rena_world_planner::unsat_diagnosis::{
    classify_unsat_5way, verify_inductive_invariant, ScheduledInflowEvent,
};
use rena_world_spi::{GraphEffect, MechanismBundle, PrefixMap};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(crate) fn collect_visible_quads(view: &dyn LoSnapshotView) -> Vec<Quad> {
    let mut out = Vec::new();
    view.visit_merged_quads(None, None, None, false, &mut |q| {
        out.push(q.clone());
        true
    });
    out
}

/// 从只读快照读取未取消定时事件并抽取 epoch 规则头谓词，供 `verify_inductive_invariant` 真实核验。
pub(crate) fn collect_snapshot_invariant_extras<'a>(
    view: &dyn LoSnapshotView,
    epoch_quads: &'a [Quad],
) -> SnapshotInvariantExtras<'a> {
    let events = read_scheduled_events(view);
    let mut scheduled_inflows = Vec::new();
    let mut scheduled_property_sets = Vec::new();
    for ev in events.into_values() {
        if ev.cancelled {
            continue;
        }
        match ev.payload {
            ScheduledActionPayload::AdjustScalarStock {
                entity_iri,
                property_iri,
                delta,
                ..
            } if delta.is_finite() => {
                scheduled_inflows.push(ScheduledInflowEvent {
                    event_id: ev.event_id,
                    entity_iri,
                    predicate_iri: property_iri,
                    delta_micros: (delta * 1_000_000.0).ceil() as i128,
                    cancelled: false,
                });
            }
            ScheduledActionPayload::SetProperty {
                entity_iri,
                property_iri,
                value,
            } => {
                let v_str = match value {
                    rena_lo_spi::JsonTerm::Iri { value } => value,
                    rena_lo_spi::JsonTerm::Literal { lexical, .. } => lexical,
                    other => serde_json::to_string(&other).unwrap_or_default(),
                };
                scheduled_property_sets.push((entity_iri, property_iri, v_str));
            }
            _ => {}
        }
    }
    let dep = extract_dependency_graph_from_quads(epoch_quads, &[]);
    let mut srl_head_predicates = BTreeSet::new();
    for rule in dep.rules {
        srl_head_predicates.extend(rule.head_predicates);
    }
    SnapshotInvariantExtras {
        epoch_quads,
        scheduled_inflows,
        scheduled_property_sets,
        srl_head_predicates,
    }
}

fn pair_visible(f: &CompiledLoSnapshotFilter, ent: &str, pred: &str) -> bool {
    let is_abs_ent =
        ent.starts_with("http://") || ent.starts_with("https://") || ent.starts_with("urn:");
    let is_abs_pred =
        pred.starts_with("http://") || pred.starts_with("https://") || pred.starts_with("urn:");
    if !is_abs_ent && !is_abs_pred {
        return true;
    }
    let s = if is_abs_ent {
        Term::NamedNode(NamedNode::new(ent))
    } else {
        Term::NamedNode(NamedNode::new("urn:rena:lo:probe:entity"))
    };
    let p = if is_abs_pred {
        NamedNode::new(pred)
    } else {
        NamedNode::new("urn:rena:lo:probe:pred")
    };
    f.is_merged_quad_visible(&Quad::triple(s, p, rena_lo_ops::str_lit("")))
}

fn filter_bundle_for_rls(
    bundle: &MechanismBundle,
    f: &CompiledLoSnapshotFilter,
) -> MechanismBundle {
    let mut out = bundle.clone();
    out.action_schemas.retain(|act| {
        act.effects.iter().all(|eff| match eff {
            GraphEffect::SetProperty {
                target, predicate, ..
            } => target.starts_with('?') || pair_visible(f, target, predicate),
            GraphEffect::SetScalar { target, stock, .. }
            | GraphEffect::JumpStock { target, stock, .. } => {
                target.starts_with('?') || pair_visible(f, target, stock)
            }
            _ => true,
        })
    });
    out.flow_templates.retain(|fl| {
        let in_ok = fl
            .inflow
            .as_ref()
            .is_none_or(|ep| ep.target.starts_with('?') || pair_visible(f, &ep.target, &ep.stock));
        let out_ok = fl
            .outflow
            .as_ref()
            .is_none_or(|ep| ep.target.starts_with('?') || pair_visible(f, &ep.target, &ep.stock));
        in_ok && out_ok
    });
    out
}

impl LoEvolveService {
    /// 提取经 Mandatory Marking RLS **事前投影** 脱敏的 `ExplorerOutboundPacket`（永不吐出 `OpaquePolicyGuard`）。
    pub fn extract_bottleneck_packet<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        incarnation: usize,
        dataset_name: &str,
        caller: &PrincipalMarkings,
        req: &BottleneckRequestDto,
    ) -> LoResult<ExplorerOutboundPacket> {
        if req.goal_expr.trim().is_empty() {
            return Err(LoError::BadRequest {
                pointer: "/goal_expr".into(),
                code: "invalid_goal_expr".into(),
                message: "goal_expr must be non-empty".into(),
                expected: "non-empty goal expression".into(),
            });
        }
        let rt = self.runtime_manager.resolve(dataset_name, incarnation)?;
        let target_ref = req
            .target_ref
            .clone()
            .unwrap_or(LoRef::Canonical { generations: None });
        let filter =
            self.rls_engine
                .build_filter_for_dataset(dataset, incarnation, dataset_name, caller)?;
        let filter_for_bundle = filter.clone();
        let resolver = RlsDatasetRefResolver {
            inner: DatasetRefResolver {
                dataset,
                runtime: &rt,
                dataset_incarnation: incarnation,
                default_cursor: 0,
            },
            filter,
        };
        // 事前投影：隐藏命名图/三元组在此步已被物理裁剪，绝不进入超图或 MUS 求解器。
        let rls_view = resolver.resolve_read(dataset_name, &target_ref, None, None, None)?;
        let visible_quads = collect_visible_quads(rls_view.as_ref());
        let active_epoch = rls_view.active_epoch();
        let epoch_entry = if active_epoch > 0 {
            self.epoch_service
                .active_epoch(dataset, incarnation, dataset_name)?
        } else {
            None
        };
        let epoch_quads = epoch_entry
            .as_ref()
            .map(|e| e.raw_quads.as_ref().as_slice())
            .unwrap_or(&[]);
        let mechs = match &epoch_entry {
            Some(e) => extract_mechanisms_from_epoch_quads(&e.raw_quads)?,
            None => Default::default(),
        };
        let filtered_bundle: Option<Arc<MechanismBundle>> = mechs.bundle.as_ref().map(|b| {
            if let Some(ref f) = filter_for_bundle {
                Arc::new(filter_bundle_for_rls(b, f))
            } else {
                Arc::clone(b)
            }
        });
        let default_unit = filtered_bundle
            .as_ref()
            .map(|b| b.clock.time_unit.as_str())
            .unwrap_or("tick");
        let clock = read_hybrid_clock(rls_view.as_ref(), default_unit);
        let prefixes = PrefixMap::default();
        let goal_summary =
            eval_goal_on_quads(&prefixes, &visible_quads, &req.goal_expr).map_err(|e| {
                LoError::BadRequest {
                    pointer: "/goal_expr".into(),
                    code: "invalid_goal_expr".into(),
                    message: e,
                    expected: "valid conjunction goal expression".into(),
                }
            })?;
        if goal_summary.satisfied {
            return Err(LoError::BadRequest {
                pointer: "/goal_expr".into(),
                code: "goal_already_satisfied".into(),
                message:
                    "goal_expr is already satisfied on current snapshot; no bottleneck cut exists"
                        .into(),
                expected: "unsatisfied goal expression".into(),
            });
        }

        let budget = req
            .budget
            .as_ref()
            .map_or_else(BottleneckCutBudget::default, |b| {
                let d = BottleneckCutBudget::default();
                BottleneckCutBudget {
                    max_hypergraph_nodes: b.max_hypergraph_nodes.unwrap_or(d.max_hypergraph_nodes),
                    max_dominator_iterations: b
                        .max_dominator_iterations
                        .unwrap_or(d.max_dominator_iterations),
                    max_mus_oracle_calls: b.max_mus_oracle_calls.unwrap_or(d.max_mus_oracle_calls),
                    max_alloc_bytes: b.max_alloc_bytes.unwrap_or(d.max_alloc_bytes),
                    max_elapsed_ms: b.max_elapsed_ms.unwrap_or(d.max_elapsed_ms),
                }
            });

        let mut dom_atoms = Vec::new();
        let mut dom_rigidities = Vec::new();
        let (mut eval_nodes, mut eval_edges, mut budget_truncated) = (0usize, 0usize, false);
        if let Some(ref bundle) = filtered_bundle {
            let (scalars, thresholds) = (BTreeMap::new(), BTreeMap::new());
            let wv = LoSnapshotWorldView::from_snapshot(
                dataset_name,
                "rls_projected",
                clock.sim_time,
                Some(Arc::clone(bundle)),
                rls_view.as_ref(),
                &scalars,
                &thresholds,
            );
            if let Some((hg, root)) = build_world_hypergraph(&wv, bundle, &req.goal_expr) {
                match compute_dominator_cut(&hg, root, &budget) {
                    DominatorCutOutcome::Converged {
                        dominator_atoms,
                        nodes_evaluated,
                        edges_evaluated,
                        ..
                    } => {
                        for a in &dominator_atoms {
                            dom_atoms.push(a.canonical_id());
                            if let Some((_, r)) = hg.atoms.iter().find(|(k, _)| k == a) {
                                dom_rigidities.push(*r);
                            }
                        }
                        eval_nodes = nodes_evaluated;
                        eval_edges = edges_evaluated;
                    }
                    DominatorCutOutcome::Truncated(_) => budget_truncated = true,
                }
            }
        }

        let mut cands: Vec<(BottleneckAtomKey, RigidityTier)> = if req
            .candidate_constraints
            .is_empty()
        {
            auto_extract_active_candidates(
                &prefixes,
                &visible_quads,
                filtered_bundle.as_deref(),
                epoch_quads,
                &goal_summary,
            )
        } else {
            req.candidate_constraints
                .iter()
                .map(candidate_to_atom)
                .map(|(k, r)| match k {
                    BottleneckAtomKey::ResourceBound {
                        entity_iri,
                        stock_predicate_iri,
                        bound_kind,
                        bound_value_bp,
                        unit_iri,
                    } => (
                        BottleneckAtomKey::ResourceBound {
                            entity_iri: expand_iri_strict(&prefixes, &entity_iri),
                            stock_predicate_iri: expand_iri_strict(&prefixes, &stock_predicate_iri),
                            bound_kind,
                            bound_value_bp,
                            unit_iri,
                        },
                        r,
                    ),
                    other => (other, r),
                })
                .collect()
        };
        if let Some(ref f) = filter_for_bundle {
            cands.retain(|(a, _)| match a {
                BottleneckAtomKey::ResourceBound {
                    entity_iri,
                    stock_predicate_iri,
                    ..
                } => pair_visible(f, entity_iri, stock_predicate_iri),
                _ => true,
            });
        }
        cands.sort();
        cands.dedup();
        let mut oracle = SemanticConstraintOracle::build(
            &goal_summary,
            &prefixes,
            &visible_quads,
            filtered_bundle.as_deref(),
            &cands,
            req.horizon_ticks,
        );
        let mus_out = if cands.is_empty() {
            None
        } else {
            Some(extract_deterministic_mus(
                &cands,
                oracle.used_non_monotone_envelope,
                &budget,
                &mut oracle,
            ))
        };
        let inv_rep = req.inductive_invariant.as_ref().map(|spec| {
            let extras = collect_snapshot_invariant_extras(rls_view.as_ref(), epoch_quads);
            let ctx = build_invariant_ctx_from_snapshot(
                &prefixes,
                &visible_quads,
                filtered_bundle.as_deref(),
                &req.goal_expr,
                extras,
            );
            verify_inductive_invariant(spec, &ctx)
        });

        let core_conflict = mus_out
            .as_ref()
            .is_some_and(|m| matches!(m.verdict, MusSearchVerdict::BackgroundCoreUnsat { .. }));
        let has_truncated = budget_truncated
            || mus_out
                .as_ref()
                .is_some_and(|m| matches!(m.verdict, MusSearchVerdict::TruncatedBudget(_)));

        // 严格仅从极小化后的真实割集原子统计 D1/D2/D3（杜绝无关噪声污染五路诊断与 packet_id）。
        let active_rigidities: Vec<RigidityTier> = match &mus_out {
            Some(m) if !m.atoms.is_empty() => m.atoms.iter().map(|a| a.rigidity).collect(),
            _ => dom_rigidities,
        };
        let has_d1 = active_rigidities.contains(&RigidityTier::RelaxableLatentPremise);
        let has_d2 = active_rigidities.iter().any(|r| {
            matches!(
                r,
                RigidityTier::RelaxableEvidenceMechanism
                    | RigidityTier::RelaxableTransitionMechanism
            )
        });
        let has_d3 = active_rigidities.contains(&RigidityTier::RelaxableProxyGoal);
        let (diag, allowed_slots) = classify_unsat_5way(
            core_conflict,
            inv_rep.as_ref(),
            has_truncated,
            has_d1,
            has_d2,
            has_d3,
        );
        let certified_inf = inv_rep.as_ref().is_some_and(|r| r.verified);
        let inv_digest = inv_rep.as_ref().filter(|r| r.verified).map(|r| {
            let d = Sha256::digest(serde_json::to_vec(r).unwrap_or_default());
            format!(
                "sha256:{}",
                d.iter().map(|b| format!("{b:02x}")).collect::<String>()
            )
        });

        let (guarantee, verified_one_min, cut_dtos, witnesses) = match mus_out {
            Some(m) => (
                Some(m.guarantee),
                m.is_verified_one_minimal,
                m.atoms.iter().map(|a| to_cut_atom_dto(&a.atom)).collect(),
                m.atoms
                    .iter()
                    .filter_map(|a| a.leave_one_out_witness_digest.clone())
                    .collect(),
            ),
            None => (
                Some(MinimalityGuarantee::KnownHypergraphDominatorCut),
                false,
                Vec::new(),
                Vec::new(),
            ),
        };

        let horizon_sim_time = req
            .horizon_ticks
            .map(|h| format!("{:.6} {}", clock.sim_time + (h as f64), clock.time_unit));

        let sig_bytes = serde_json::to_vec(&(
            dataset_name,
            &target_ref,
            clock.tick,
            active_epoch,
            &diag,
            &cut_dtos,
            &dom_atoms,
        ))
        .unwrap_or_default();
        let pid_hex: String = Sha256::digest(&sig_bytes)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();

        let base_cursor = rls_view.cursor().max(clock.tick);
        Ok(ExplorerOutboundPacket {
            protocol: EXPLORER_PROTOCOL_V1.into(),
            packet_id: format!("bcut_{pid_hex}"),
            dataset: dataset_name.to_string(),
            target_ref,
            cursor: clock.tick,
            schema_epoch: active_epoch,
            clock,
            diagnosis_5way: diag,
            scope_bound: CutScopeBound {
                schema_epoch: active_epoch,
                base_cursor,
                evaluated_hypergraph_nodes: eval_nodes,
                evaluated_hypergraph_edges: eval_edges,
                horizon_ticks: req.horizon_ticks.unwrap_or(0),
                horizon_sim_time,
                horizon_is_business_deadline: req.horizon_is_business_deadline.unwrap_or(false),
                beam_width_complete: !has_truncated,
                budget_truncated: has_truncated,
                certified_infinite_horizon_unreachable: certified_inf,
                inductive_invariant_digest: inv_digest,
            },
            minimality_guarantee: guarantee,
            is_verified_one_minimal: verified_one_min,
            minimal_cut_atoms: cut_dtos,
            leave_one_out_witness_digests: witnesses,
            dominator_cut_atoms: dom_atoms,
            allowed_change_slots: allowed_slots,
        })
    }
}
