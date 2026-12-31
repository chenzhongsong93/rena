//! Living Ontology v2 融合只读唤醒管线 `LoAwakenService`（`T-02..T-08, T-18..T-20`）。

use crate::awaken_types::{
    AwakenMetaDto, AwakenRequest, AwakenResponse, AwakenTruncations, BeliefTruthEntryDto,
    EpistemicPerspectiveViewDto, LoReadCache,
};
use crate::canonical_snapshot::CanonicalSnapshotView;
use crate::op2_rule_eval::{eval_lo_rules, Op2EvalInput, Op2EvalOutput};
use crate::op3_scoped::{run_scoped_op3_validation_with_derived, ScopedOp3Output};
use crate::op5_ppr_awaken::{run_ppr_awaken, Op5AwakenOutput, Op5RunInput};
use crate::schema_epoch::{CompiledEpochEntry, SchemaEpochService};
use crate::sparql_bridge::LoSparqlBridge;
use crate::{borrowed_or_collect, check_cancel, collect_json_term_iris};
use rena_lo_ops::{
    compute_convergences, compute_request_digest, infer_perspectives_from_focus, resolve_ablation,
    validate_staleness_weight,
};
use rena_lo_spi::{
    EpistemicStageOutput, ExposureFanoutCapEntry, LoError, LoResult, LoSnapshotView, MetaBindings,
    OpenCollapseReadOp, SchemaEpochSnapshot, ScopedShaclViolationDto, LO_SH_VIOLATION,
};
use rena_lo_verify::{derive_awaken_epistemic_receipt, AwakenReceiptInputs};
use rena_rdf::term::Quad;
use rena_storage::Dataset;
use rena_world_epistemic::{
    materialize_scoped_effective_quads, LoEpistemicGraphIndex, LoEpistemicProjection,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// `LoAwakenService` 内部全量语义结果（保留未受展示预算截断的信号集合与分面总和，供风洞消费）
pub(crate) struct AwakenWithSemantics {
    pub response: AwakenResponse,
    pub full_signal_keys: BTreeSet<(String, String)>,
    pub full_signal_predicates: BTreeSet<String>,
    pub full_facet_totals: BTreeMap<String, f64>,
    pub full_dormant_node_count: usize,
    pub full_bridge_count: usize,
}

/// Living Ontology v2 融合只读唤醒服务
pub struct LoAwakenService {
    epoch_service: Arc<SchemaEpochService>,
    bridge: Arc<LoSparqlBridge>,
    read_cache: LoReadCache,
    open_collapse_hook: Option<Arc<dyn OpenCollapseReadOp>>,
}

impl LoAwakenService {
    pub fn new(epoch_service: Arc<SchemaEpochService>) -> Self {
        Self {
            epoch_service,
            bridge: Arc::new(LoSparqlBridge::new()),
            read_cache: LoReadCache::new(),
            open_collapse_hook: None,
        }
    }

    pub fn evict_dataset(&self, dataset_name: &str) {
        self.epoch_service.evict_dataset(dataset_name);
        self.read_cache.evict_dataset(dataset_name);
    }

    pub fn with_open_collapse_hook(mut self, hook: Arc<dyn OpenCollapseReadOp>) -> Self {
        self.open_collapse_hook = Some(hook);
        self
    }

    pub fn epoch_service(&self) -> &Arc<SchemaEpochService> {
        &self.epoch_service
    }

    /// 针对任意 `Dataset` 执行单快照原子 `POST /lo/awaken`
    #[allow(clippy::too_many_arguments)]
    pub fn awaken_dataset<D: Dataset>(
        &self,
        dataset: &D,
        dataset_incarnation: usize,
        dataset_name: &str,
        req: &AwakenRequest,
        caller_is_omniscient_exempt: bool,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<AwakenResponse> {
        check_cancel(cancel)?;
        let snap = CanonicalSnapshotView::capture(
            dataset,
            dataset_name,
            dataset_incarnation,
            req.cursor,
            None,
            None,
        )?;
        let epoch_entry =
            self.epoch_service
                .active_epoch(dataset, dataset_incarnation, dataset_name)?;
        self.awaken_snapshot(
            &snap,
            epoch_entry.as_deref(),
            req,
            caller_is_omniscient_exempt,
            cancel,
        )
    }

    /// 针对已有只读逻辑快照 `LoSnapshotView` 执行融合唤醒（供风洞/回滚复用）
    pub fn awaken_snapshot(
        &self,
        snap: &dyn LoSnapshotView,
        epoch_entry: Option<&CompiledEpochEntry>,
        req: &AwakenRequest,
        caller_is_omniscient_exempt: bool,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<AwakenResponse> {
        self.awaken_snapshot_with_options(
            snap,
            epoch_entry,
            req,
            caller_is_omniscient_exempt,
            cancel,
            false,
            None,
            true,
        )
        .map(|out| out.response)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn awaken_snapshot_with_options(
        &self,
        snap: &dyn LoSnapshotView,
        epoch_entry: Option<&CompiledEpochEntry>,
        req: &AwakenRequest,
        caller_is_omniscient_exempt: bool,
        cancel: Option<&AtomicBool>,
        bypass_cache: bool,
        precollected_quads: Option<&[Quad]>,
        allow_nested_op5_spawn: bool,
    ) -> LoResult<AwakenWithSemantics> {
        self.awaken_snapshot_with_options_rls(
            snap,
            epoch_entry,
            req,
            caller_is_omniscient_exempt,
            cancel,
            bypass_cache,
            precollected_quads,
            allow_nested_op5_spawn,
            None,
        )
    }

    /// 带 RLS 指纹隔离缓存的只读逻辑快照唤醒入口。
    #[allow(clippy::too_many_arguments)]
    pub fn awaken_snapshot_rls(
        &self,
        snap: &dyn LoSnapshotView,
        epoch_entry: Option<&CompiledEpochEntry>,
        req: &AwakenRequest,
        caller_is_omniscient_exempt: bool,
        cancel: Option<&AtomicBool>,
        rls_fp: Option<[u8; 32]>,
    ) -> LoResult<AwakenResponse> {
        self.awaken_snapshot_with_options_rls(
            snap,
            epoch_entry,
            req,
            caller_is_omniscient_exempt,
            cancel,
            false,
            None,
            true,
            rls_fp,
        )
        .map(|out| out.response)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn awaken_snapshot_with_options_rls(
        &self,
        snap: &dyn LoSnapshotView,
        epoch_entry: Option<&CompiledEpochEntry>,
        req: &AwakenRequest,
        caller_is_omniscient_exempt: bool,
        cancel: Option<&AtomicBool>,
        bypass_cache: bool,
        precollected_quads: Option<&[Quad]>,
        allow_nested_op5_spawn: bool,
        rls_fp: Option<[u8; 32]>,
    ) -> LoResult<AwakenWithSemantics> {
        check_cancel(cancel)?;
        let staleness_weight = validate_staleness_weight(req.staleness_weight)?;
        let ablation = resolve_ablation(req.ablate.as_ref());
        if ablation.disable_epistemic_mask
            && (!caller_is_omniscient_exempt || req.caller_scope_actor.is_some())
        {
            return Err(LoError::Forbidden(
                "ablation.disable_epistemic_mask requires omniscient author/admin caller without actor scoping"
                    .into(),
            ));
        }

        let ablation_bits = ablation.ablation_mask_bits();
        let cache_key = snap.cache_key(ablation_bits, None);
        let skip_cache = matches!(snap.resolved_ref(), rena_lo_spi::LoRef::Overlay { .. })
            || cache_key.delta_digest.is_some();
        let mut digest_req = req.clone();
        if digest_req.staleness_weight == Some(0.0) {
            digest_req.staleness_weight = Some(0.0);
        }
        let mut req_digest = compute_request_digest(&digest_req, ablation_bits);
        if let Some(fp) = rls_fp {
            for (dst, src) in req_digest.iter_mut().zip(fp.iter()) {
                *dst ^= *src;
            }
        }
        let ds_key = (snap.dataset_incarnation(), snap.dataset_name().to_string());
        let full_key = (cache_key, req_digest);

        if !skip_cache && !bypass_cache {
            if let Some(mut hit) = self.read_cache.get(&ds_key, &full_key) {
                hit.meta.cache_hit = true;
                return Ok(AwakenWithSemantics {
                    full_signal_keys: BTreeSet::new(),
                    full_signal_predicates: BTreeSet::new(),
                    full_facet_totals: BTreeMap::new(),
                    full_dormant_node_count: hit.dormant_nodes.len(),
                    full_bridge_count: hit.dual_focus_bridges.len(),
                    response: hit,
                });
            }
        }

        let include_open_facts = req.include_open_facts && !ablation.disable_open_facts_overlay;
        let mut all_buf = Vec::new();
        let all_quads =
            borrowed_or_collect(snap, include_open_facts, precollected_quads, &mut all_buf);

        let default_bindings = MetaBindings::default();
        let bindings = epoch_entry
            .map(|e| e.snapshot.bindings.as_ref())
            .unwrap_or(&default_bindings);

        let is_actor_scoped = req.caller_scope_actor.is_some();
        let target_perspectives: Vec<String> = if let Some(actor) = &req.caller_scope_actor {
            vec![actor.clone()]
        } else if !req.perspectives.is_empty() {
            req.perspectives.clone()
        } else {
            infer_perspectives_from_focus(all_quads, bindings, &req.focus)
        };

        let run_op1 = || -> LoResult<_> {
            let mut epistemic_views = Vec::new();
            let mut epistemic_gaps = Vec::new();
            let mut fanout_capped: Vec<ExposureFanoutCapEntry> = Vec::new();
            let mut op1_touched = BTreeSet::new();
            let mut scoped_projection: Option<LoEpistemicProjection> = None;
            let mut primary_epistemic_stage = EpistemicStageOutput::default();

            if !ablation.disable_epistemic_mask && !target_perspectives.is_empty() {
                let include_world_gaps = !is_actor_scoped;
                let op1_index =
                    LoEpistemicGraphIndex::build(all_quads, bindings, Some(snap.cursor()), cancel)?;
                for (idx, p_iri) in target_perspectives.iter().enumerate() {
                    check_cancel(cancel)?;
                    let proj = op1_index.project_perspective(
                        all_quads,
                        p_iri,
                        include_world_gaps,
                        is_actor_scoped,
                        cancel,
                    )?;
                    if idx == 0 {
                        primary_epistemic_stage = proj.stage_output.clone();
                    }
                    for cap in &proj.stage_output.exposure_fanout_capped {
                        if !fanout_capped.contains(cap) {
                            fanout_capped.push(cap.clone());
                        }
                    }
                    for peer in &proj.exposed_peers {
                        op1_touched.insert(peer.clone());
                    }
                    let beliefs = proj
                        .belief_truths
                        .iter()
                        .map(|(triple, &truth_value)| BeliefTruthEntryDto {
                            triple: triple.clone(),
                            truth_value,
                        })
                        .collect();
                    epistemic_views.push(EpistemicPerspectiveViewDto {
                        perspective_iri: proj.perspective_iri.clone(),
                        exposed_peers: proj.exposed_peers.iter().cloned().collect(),
                        visible_triple_count: proj.stage_output.visible_triple_count,
                        beliefs,
                    });
                    if is_actor_scoped {
                        scoped_projection = Some(proj);
                    } else {
                        for g in &proj.gaps {
                            collect_json_term_iris(&g.triple.s, &mut op1_touched);
                            collect_json_term_iris(&g.triple.o, &mut op1_touched);
                            op1_touched.insert(g.perspective_iri.clone());
                        }
                        epistemic_gaps.extend(proj.gaps);
                    }
                }
            }
            Ok((
                epistemic_views,
                epistemic_gaps,
                fanout_capped,
                op1_touched,
                scoped_projection,
                primary_epistemic_stage,
            ))
        };

        let run_op2_op3 = |effective: &[Quad],
                           fanout_capped: &[ExposureFanoutCapEntry]|
         -> LoResult<(Op2EvalOutput, ScopedOp3Output)> {
            let op2_out = if let Some(entry) = epoch_entry {
                eval_lo_rules(
                    &self.bridge,
                    &Op2EvalInput {
                        base_quads: effective,
                        epoch_entry: entry,
                        cursor: snap.cursor(),
                        ablation: &ablation,
                        facets_include: &req.facets.include,
                        facets_exclude: &req.facets.exclude,
                        rank_by: req.rank_by.as_deref(),
                        max_signals: req.budget.max_signals,
                        fanout_capped,
                        cancel,
                    },
                )?
            } else {
                Default::default()
            };
            // OP3 在 OP2 推理闭包稳定后的授权图上执行；受限态亦运行校验并关闭重分类建议防信息差泄露
            let op3_out = run_scoped_op3_validation_with_derived(
                Arc::clone(&self.bridge),
                epoch_entry,
                effective,
                &op2_out.derived_quads,
                snap,
                &ablation,
                !is_actor_scoped,
            )?;
            Ok((op2_out, op3_out))
        };

        let run_op5 = |effective: &[Quad]| -> LoResult<Op5AwakenOutput> {
            run_ppr_awaken(&Op5RunInput {
                quads: effective,
                bindings,
                focus: &req.focus,
                target_anchors: &req.target_anchors,
                cursor: snap.cursor(),
                staleness_weight,
                staleness_window_cursors: req.staleness_window_cursors,
                ablation: &ablation,
                max_dormant_nodes: req.budget.max_dormant_nodes,
                max_bridges: req.budget.max_bridges,
                cancel,
            })
        };

        let can_run_op5 = !ablation.disable_ppr_awaken && !req.focus.is_empty();
        let (
            (
                epistemic_views,
                epistemic_gaps,
                fanout_capped,
                op1_touched,
                scoped_projection,
                primary_epistemic_stage,
            ),
            (op2_out, op3_out),
            op5_out,
        ) = if !is_actor_scoped && can_run_op5 && allow_nested_op5_spawn {
            std::thread::scope(|scope| {
                let op5_h = scope.spawn(|| run_op5(all_quads));
                let op1_res = run_op1();
                let op23_res = match &op1_res {
                    Ok((_, _, fc, _, _, _)) => run_op2_op3(all_quads, fc),
                    Err(_) => Ok(Default::default()),
                };
                let op5_res = op5_h
                    .join()
                    .map_err(|_| LoError::Internal("OP5 worker panicked".into()))?;
                Ok::<_, LoError>((op1_res?, op23_res?, op5_res?))
            })?
        } else {
            let op1 = run_op1()?;
            // 单角色隔离态下，按可见子图 + 信念物化/屏蔽构造 effective_quads，杜绝密态旁路
            let scoped_owned;
            let effective_quads: &[Quad] = if let Some(ref proj) = op1.4 {
                scoped_owned = materialize_scoped_effective_quads(all_quads, proj);
                &scoped_owned
            } else {
                all_quads
            };
            let (op23, op5) = if can_run_op5 && allow_nested_op5_spawn {
                std::thread::scope(|scope| {
                    let op5_h = scope.spawn(|| run_op5(effective_quads));
                    let op23_res = run_op2_op3(effective_quads, &op1.2);
                    let op5_res = op5_h
                        .join()
                        .map_err(|_| LoError::Internal("OP5 worker panicked".into()))?;
                    Ok::<_, LoError>((op23_res?, op5_res?))
                })?
            } else if can_run_op5 {
                let op23_res = run_op2_op3(effective_quads, &op1.2)?;
                let op5_res = run_op5(effective_quads)?;
                (op23_res, op5_res)
            } else {
                (run_op2_op3(effective_quads, &op1.2)?, Default::default())
            };
            (op1, op23, op5)
        };
        let _ = scoped_projection;

        let open_slots = if is_actor_scoped {
            Vec::new()
        } else if let Some(hook) = &self.open_collapse_hook {
            let empty_epoch = SchemaEpochSnapshot {
                epoch: snap.active_epoch(),
                activated_at_state_gen: 0,
                schema_digest: String::new(),
                bindings: Arc::new(bindings.clone()),
                warnings: Vec::new(),
            };
            let ep_snap = epoch_entry.map(|e| &e.snapshot).unwrap_or(&empty_epoch);
            let mut touched: BTreeSet<String> = req.focus.iter().cloned().collect();
            touched.extend(op2_out.touched_entities.iter().cloned());
            touched.extend(op5_out.touched_entities.iter().cloned());
            // Carbon B3 铁律：传入 OP4 时硬编码 include_open_facts = false
            let open_out = hook.inspect_on_awaken(
                snap,
                ep_snap,
                &primary_epistemic_stage,
                &touched,
                &ablation,
                false,
                cancel,
            )?;
            open_out.collapse_menus
        } else {
            Vec::new()
        };

        let display_budget_truncated = op2_out.truncations.signals_capped
            || op5_out.truncations.ppr_bridges_capped
            || op5_out.truncations.dormant_nodes_capped;
        let covered_sources: BTreeSet<String> = match &req.caller_scope_actor {
            Some(actor) => BTreeSet::from([format!("scoped_view:{actor}")]),
            None => snap.graph_generations().keys().cloned().collect(),
        };
        let epistemic_receipt = derive_awaken_epistemic_receipt(&AwakenReceiptInputs {
            cursor: snap.cursor(),
            schema_epoch: snap.active_epoch(),
            has_active_epoch: epoch_entry.is_some(),
            scoped_actor: req.caller_scope_actor.as_deref(),
            shacl_violations: &op3_out.violations,
            exposure_fanout_capped_count: fanout_capped.len(),
            not_rules_suspended_by_fanout_cap: op2_out
                .truncations
                .not_rules_suspended_by_fanout_cap,
            suspended_rule_iris: &op2_out.truncations.suspended_rule_iris,
            proof_truncated: op2_out.truncations.proof_truncated,
            srl_compute_capped: op2_out.truncations.srl_compute_capped,
            ppr_beam_pruned: op5_out.truncations.ppr_beam_pruned,
            unscoped_naked_triples_skipped: op3_out.unscoped_naked_triples_skipped,
            open_slot_count: open_slots.len(),
            ablation_active: ablation.is_any_active(),
            covered_sources,
            covered_predicates: op2_out.full_signal_predicates.clone(),
            factored_hypotheses: req.factored_hypotheses.as_ref(),
        });

        let resp = AwakenResponse {
            meta: AwakenMetaDto {
                dataset: snap.dataset_name().to_string(),
                dataset_generation: snap.dataset_generation(),
                effective_state_generation: snap.effective_state_generation(),
                schema_epoch: snap.active_epoch(),
                cursor: snap.cursor(),
                authority_mode: snap.authority_mode(),
                graph_generations: snap.graph_generations().clone(),
                cache_hit: false,
                ablation_active: ablation.is_any_active(),
                ablation_mask_bits: ablation_bits,
                scoped_actor: req.caller_scope_actor.clone(),
            },
            epistemic_views,
            epistemic_gaps,
            signal_facets: op2_out.signal_facets,
            dormant_nodes: op5_out.dormant_nodes,
            dual_focus_bridges: op5_out.dual_focus_bridges,
            convergences: compute_convergences(
                &op1_touched,
                &op2_out.touched_entities,
                &op5_out.touched_entities,
            ),
            open_slots,
            shacl_violations: op3_out.violations,
            reclassify_hints: op3_out.reclassify_hints,
            truncations: AwakenTruncations {
                exposure_fanout_capped: fanout_capped,
                not_rules_suspended_by_fanout_cap: op2_out
                    .truncations
                    .not_rules_suspended_by_fanout_cap,
                suspended_rule_iris: op2_out.truncations.suspended_rule_iris,
                proof_truncated: op2_out.truncations.proof_truncated,
                signals_capped: op2_out.truncations.signals_capped,
                ppr_bridges_capped: op5_out.truncations.ppr_bridges_capped,
                dormant_nodes_capped: op5_out.truncations.dormant_nodes_capped,
                srl_compute_capped: op2_out.truncations.srl_compute_capped,
                ppr_beam_pruned: op5_out.truncations.ppr_beam_pruned,
                display_budget_truncated,
                unscoped_naked_triples_skipped: op3_out.unscoped_naked_triples_skipped,
            },
            epistemic_receipt,
        };

        if !skip_cache && !bypass_cache {
            self.read_cache.put(ds_key, full_key, resp.clone());
        }
        Ok(AwakenWithSemantics {
            response: resp,
            full_signal_keys: op2_out.full_signal_keys,
            full_signal_predicates: op2_out.full_signal_predicates,
            full_facet_totals: op2_out.full_facet_totals,
            full_dormant_node_count: op5_out.full_dormant_node_count,
            full_bridge_count: op5_out.full_bridge_count,
        })
    }

    /// 内部受控方法：为 `OP6` 受限角色风洞检测候选相对基线新增的隐蔽世界 `sh:Violation`（外部调用只得脱敏结果）
    pub(crate) fn eval_objective_hard_violations_with_quads(
        &self,
        snap: &dyn LoSnapshotView,
        epoch_entry: Option<&CompiledEpochEntry>,
        req: &AwakenRequest,
        precollected_quads: Option<&[Quad]>,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<Vec<ScopedShaclViolationDto>> {
        let Some(entry) = epoch_entry.filter(|e| e.user_shapes.is_some()) else {
            return Ok(Vec::new());
        };
        check_cancel(cancel)?;
        let ablation = resolve_ablation(req.ablate.as_ref());
        let include_open_facts = req.include_open_facts && !ablation.disable_open_facts_overlay;
        let mut all_buf = Vec::new();
        let all_quads =
            borrowed_or_collect(snap, include_open_facts, precollected_quads, &mut all_buf);
        let derived_quads = if ablation.disable_srl_rules || entry.ruleset.is_none() {
            Vec::new()
        } else {
            let empty = BTreeSet::new();
            let input = Op2EvalInput {
                base_quads: all_quads,
                epoch_entry: entry,
                cursor: snap.cursor(),
                ablation: &ablation,
                facets_include: &empty,
                facets_exclude: &empty,
                rank_by: None,
                max_signals: 0,
                fanout_capped: &[],
                cancel,
            };
            eval_lo_rules(&self.bridge, &input)?.derived_quads
        };
        let out = run_scoped_op3_validation_with_derived(
            Arc::clone(&self.bridge),
            Some(entry),
            all_quads,
            &derived_quads,
            snap,
            &ablation,
            false,
        )?;
        Ok(out
            .violations
            .into_iter()
            .filter(|v| v.severity == LO_SH_VIOLATION)
            .collect())
    }
}
