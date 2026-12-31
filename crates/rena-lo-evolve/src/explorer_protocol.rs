//! `rena-explorer/1` 入站五道沙盒防火墙与类型级 `Zero Direct Commit` 评估器（`0 HashMap/HashSet`）。

use crate::clock::read_hybrid_clock;
use crate::evolve::LoEvolveService;
use crate::evolve_mech_compiler::extract_mechanisms_from_epoch_quads;
use crate::explorer_bottleneck::{collect_snapshot_invariant_extras, collect_visible_quads};
pub use crate::explorer_gates::map_cut_budget_trigger;
use crate::explorer_gates::{
    check_auth_lattice_with_policy, check_patch_valid_from_cursor, map_change_slot,
    resolve_firewall_pointer, validate_slot_purity,
};
use crate::refs_ops::parse_quad_inputs;
use crate::resolver::{DatasetRefResolver, RlsDatasetRefResolver};
use rena_lo_engine::{
    eval_lo_rules, run_scoped_op3_validation_with_derived, LoSparqlBridge, Op2EvalInput,
};
use rena_lo_ops::{compute_quads_digest, parse_payload_quads};
use rena_lo_spi::explorer::{
    ExplorerChangeSlot, ExplorerInboundProposal, NextPromotionGate, EXPLORER_PROTOCOL_V1,
};
use rena_lo_spi::{
    validate_user_delta_quads, AblationSpec, JsonTerm, LoError, LoResult, LoSnapshotView,
    OverlaySnapshotView, RefResolverReadPort,
};
use rena_lo_verify::{
    admit_open_hypothesis, evaluate_explorer_firewall,
    evaluate_ripple_candidate_verification_prepared, prepare_ripple_verification_with_context,
    EpistemicReceiptDto, EpistemicVerdictStatus, FirewallDecision, OnlineRippleVerificationSpec,
    ProposalMutation, QualificationLevel,
};
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::Term;
use rena_storage::{Dataset, PrincipalMarkings};
use rena_world_kernel::auth_lattice::AuthLatticePolicy;
use rena_world_planner::explorer_helpers::{build_invariant_ctx_from_snapshot, eval_goal_on_quads};
use rena_world_planner::unsat_diagnosis::verify_inductive_invariant;
use rena_world_spi::PrefixMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

/// 入站探索提案沙盒评估回执（`canonical_or_branch_mutated` 恒为 `false`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorerEvaluationReceiptV1 {
    pub protocol: String,
    pub proposal_id: String,
    pub canonical_or_branch_mutated: bool,
    pub firewall_decision: FirewallDecision,
    pub post_inference_shacl_conforms: bool,
    pub shacl_violation_count: usize,
    pub goal_satisfied_in_sandbox: bool,
    pub verdict: EpistemicVerdictStatus,
    pub qualification_level: QualificationLevel,
    pub replay_state_digest: String,
    pub next_promotion_gate: NextPromotionGate,
}

impl LoEvolveService {
    /// 为指定数据集注册显式 `AuthLatticePolicy`（Default-Deny，`ExplicitDeny ≻ Allow`）。
    pub fn set_auth_lattice_policy(&self, dataset_name: &str, policy: AuthLatticePolicy) {
        if let Ok(mut guard) = self.auth_policies.write() {
            guard.insert(dataset_name.to_string(), policy);
        }
    }

    /// 执行 `rena-explorer/1` 五道同步沙盒门禁（函数仅持只读快照视图，物理不可写存储）。
    pub fn simulate_explorer_proposal<D: Dataset + Send + Sync>(
        &self,
        dataset: &D,
        incarnation: usize,
        dataset_name: &str,
        caller: &PrincipalMarkings,
        prop: &ExplorerInboundProposal<OnlineRippleVerificationSpec>,
    ) -> LoResult<ExplorerEvaluationReceiptV1> {
        // Gate 1: 协议版本、权限半格（Default-Deny / ExplicitDeny ≻ Allow）、RLS 与 Epoch/Cursor CAS 锚定。
        if prop.protocol != EXPLORER_PROTOCOL_V1 {
            return Err(LoError::BadRequest {
                pointer: "/protocol".into(),
                code: "unsupported_explorer_protocol".into(),
                message: format!(
                    "unsupported explorer protocol '{}', expected '{EXPLORER_PROTOCOL_V1}'",
                    prop.protocol
                ),
                expected: EXPLORER_PROTOCOL_V1.into(),
            });
        }
        let explicit_pol = self
            .auth_policies
            .read()
            .ok()
            .and_then(|g| g.get(dataset_name).cloned());
        check_auth_lattice_with_policy(explicit_pol, caller)?;

        let rt = self.runtime_manager.resolve(dataset_name, incarnation)?;
        let filter =
            self.rls_engine
                .build_filter_for_dataset(dataset, incarnation, dataset_name, caller)?;
        let filter_check = filter.clone();
        let resolver = RlsDatasetRefResolver {
            inner: DatasetRefResolver {
                dataset,
                runtime: &rt,
                dataset_incarnation: incarnation,
                default_cursor: 0,
            },
            filter,
        };
        let rls_view: Arc<dyn LoSnapshotView> =
            resolver.resolve_read(dataset_name, &prop.target_ref, None, None, None)?;
        let live_epoch = rls_view.active_epoch();
        if prop.base_epoch != live_epoch {
            return Err(LoError::EpochConflict {
                expected: prop.base_epoch,
                actual: live_epoch,
            });
        }
        let live_clock = read_hybrid_clock(rls_view.as_ref(), "tick");
        if prop.base_cursor != live_clock.tick {
            return Err(LoError::Structured {
                status: 409,
                code: "cursor_conflict".into(),
                message: format!(
                    "expected base_cursor {}, live clock tick is {}",
                    prop.base_cursor, live_clock.tick
                ),
                details: serde_json::json!({
                    "pointer": "/base_cursor",
                    "expected": prop.base_cursor,
                    "actual": live_clock.tick,
                }),
            });
        }

        let adds = parse_quad_inputs(&prop.adds, None, "/adds")?;
        let deletes = parse_quad_inputs(&prop.deletes, None, "/deletes")?;
        validate_user_delta_quads(&adds, &deletes, "")?;
        if let Some(ref f) = filter_check {
            for (ptr, slice) in [("/adds", &adds), ("/deletes", &deletes)] {
                if slice.iter().any(|q| !f.is_merged_quad_visible(q)) {
                    return Err(LoError::Structured {
                        status: 403,
                        code: "insufficient_auth_lattice".into(),
                        message: "sandbox delta references hidden marking graph or restricted term"
                            .into(),
                        details: serde_json::json!({ "pointer": ptr }),
                    });
                }
            }
        }
        let patch_quads = match &prop.candidate_schema_patch_trig {
            Some(raw) if !raw.trim().is_empty() => {
                parse_payload_quads(raw.as_bytes(), RdfFormat::TriG)
                    .or_else(|_| parse_payload_quads(raw.as_bytes(), RdfFormat::Turtle))?
            }
            _ => Vec::new(),
        };

        // Gate 2: 五维槽位纯度矩阵、开放假说可证伪句柄、全游标单调性及反自证后向依赖锥审查。
        validate_slot_purity(
            prop.change_slot,
            &adds,
            &deletes,
            &patch_quads,
            prop.reencoded_goal_expr.as_deref(),
        )?;
        let mapped_slot = map_change_slot(prop.change_slot);
        if matches!(
            prop.change_slot,
            ExplorerChangeSlot::D1
                | ExplorerChangeSlot::D2Evid
                | ExplorerChangeSlot::D2Trans
                | ExplorerChangeSlot::D3
        ) {
            let probe = ProposalMutation {
                proposal_id: prop.proposal_id.clone(),
                slot: mapped_slot,
                target_predicates_written: BTreeSet::new(),
                added_rules: Vec::new(),
                added_sub_properties: Vec::new(),
                added_property_chains: Vec::new(),
                added_same_as_aliases: Vec::new(),
                authorized_transition: true,
                preconditions_met: true,
                resource_deducted: true,
                effective_cursor: prop.effective_cursor,
                current_cursor: live_clock.tick,
                distinguishing_expectations: prop.distinguishing_expectations.clone(),
                competing_explanations: prop.competing_explanations.clone(),
                pending_checks: prop.pending_checks.clone(),
            };
            admit_open_hypothesis(&probe).map_err(|e| LoError::Structured {
                status: 422,
                code: "UNTESTABLE_OPEN_HYPOTHESIS".into(),
                message: e.to_string(),
                details: serde_json::json!({ "pointer": "/distinguishing_expectations" }),
            })?;
        }
        if matches!(
            prop.change_slot,
            ExplorerChangeSlot::D2Evid | ExplorerChangeSlot::D2Trans
        ) {
            if prop.effective_cursor < live_clock.tick {
                return Err(LoError::Structured {
                    status: 422,
                    code: "RETROACTIVE_HISTORY_VIOLATION".into(),
                    message: format!(
                        "effective_cursor {} < live clock tick {}",
                        prop.effective_cursor, live_clock.tick
                    ),
                    details: serde_json::json!({ "pointer": "/effective_cursor" }),
                });
            }
            check_patch_valid_from_cursor(&patch_quads, live_clock.tick)?;
        }

        let base_epoch_entry = if live_epoch > 0 {
            self.epoch_service
                .active_epoch(dataset, incarnation, dataset_name)?
        } else {
            None
        };
        let epoch_quads = base_epoch_entry
            .as_ref()
            .map(|e| e.raw_quads.as_ref().as_slice())
            .unwrap_or(&[]);
        let base_quads = collect_visible_quads(rls_view.as_ref());
        let fw_decision = evaluate_explorer_firewall(
            &prop.proposal_id,
            mapped_slot,
            &adds,
            &deletes,
            &patch_quads,
            epoch_quads,
            &base_quads,
            prop.effective_cursor,
            live_clock.tick,
            &prop.distinguishing_expectations,
            &prop.competing_explanations,
            &prop.pending_checks,
        );
        if let FirewallDecision::Rejected {
            reason_code,
            violated_predicates,
            cone_traces,
        } = &fw_decision
        {
            let pointer = resolve_firewall_pointer(
                &adds,
                &deletes,
                &patch_quads,
                violated_predicates,
                cone_traces,
            );
            return Err(LoError::Structured {
                status: 422,
                code: reason_code.clone(),
                message: format!(
                    "explorer proposal rejected by commit firewall: {}",
                    violated_predicates.join(", ")
                ),
                details: serde_json::json!({
                    "pointer": pointer,
                    "violated_predicates": violated_predicates,
                    "cone_traces": cone_traces,
                }),
            });
        }

        // Gate 3: 纯内存只读 Overlay 试演（无写锁、无写句柄、零污染 Epoch 缓存）。
        let overlay = OverlaySnapshotView::new(
            Arc::clone(&rls_view),
            format!("explorer-{}", prop.proposal_id),
            adds.clone(),
            &deletes,
            Some(prop.effective_cursor),
        );
        let sandbox_quads = collect_visible_quads(&overlay);
        let ephemeral_epoch = if !patch_quads.is_empty() {
            Some(
                self.epoch_service
                    .compile_ephemeral_epoch(base_epoch_entry.as_deref(), &patch_quads)?,
            )
        } else {
            base_epoch_entry.as_deref().cloned()
        };
        let eff_epoch_quads = ephemeral_epoch
            .as_ref()
            .map(|e| e.raw_quads.as_ref().as_slice())
            .unwrap_or(&[]);
        let mechs = match &ephemeral_epoch {
            Some(e) => extract_mechanisms_from_epoch_quads(&e.raw_quads)?,
            None => Default::default(),
        };
        let prefixes = PrefixMap::default();
        let active_goal_expr = match prop.change_slot {
            ExplorerChangeSlot::D3 => prop.reencoded_goal_expr.as_deref(),
            _ => prop.goal_expr.as_deref(),
        };

        if let Some(ref cert) = prop.inductive_invariant {
            let extras = collect_snapshot_invariant_extras(rls_view.as_ref(), eff_epoch_quads);
            let ctx = build_invariant_ctx_from_snapshot(
                &prefixes,
                &sandbox_quads,
                mechs.bundle.as_deref(),
                active_goal_expr.unwrap_or(""),
                extras,
            );
            let rep = verify_inductive_invariant(cert, &ctx);
            if !rep.verified {
                return Err(LoError::Structured {
                    status: 422,
                    code: "INVALID_INVARIANT_CERTIFICATE".into(),
                    message: format!(
                        "inductive invariant '{}' failed verification: {}",
                        rep.certificate_id,
                        rep.counterexamples.join("; ")
                    ),
                    details: serde_json::json!({
                        "pointer": "/inductive_invariant",
                        "counterexamples": rep.counterexamples,
                    }),
                });
            }
        }

        let bridge = Arc::new(LoSparqlBridge::new());
        let ablation = AblationSpec::default();
        let derived_quads = if let Some(ref entry) = ephemeral_epoch {
            eval_lo_rules(
                &bridge,
                &Op2EvalInput {
                    base_quads: &sandbox_quads,
                    epoch_entry: entry,
                    cursor: prop.effective_cursor,
                    ablation: &ablation,
                    facets_include: &BTreeSet::new(),
                    facets_exclude: &BTreeSet::new(),
                    rank_by: None,
                    max_signals: 256,
                    fanout_capped: &[],
                    cancel: None,
                },
            )?
            .derived_quads
        } else {
            Vec::new()
        };

        // Gate 4: 推理后硬 SHACL 核验 + 目标求值 + 非短路 Pass-2/Fiber/C3 合并回执。
        let op3 = run_scoped_op3_validation_with_derived(
            bridge,
            ephemeral_epoch.as_ref(),
            &sandbox_quads,
            &derived_quads,
            &overlay,
            &ablation,
            false,
        )?;
        let violation_count = op3.violations.len();
        let conforms = violation_count == 0;
        let mut merged_quads = sandbox_quads.clone();
        merged_quads.extend(derived_quads.iter().cloned());
        let goal_ok = match active_goal_expr {
            Some(expr) if !expr.trim().is_empty() => {
                eval_goal_on_quads(&prefixes, &merged_quads, expr)
                    .map_err(|e| LoError::BadRequest {
                        pointer: if prop.change_slot == ExplorerChangeSlot::D3 {
                            "/reencoded_goal_expr"
                        } else {
                            "/goal_expr"
                        }
                        .into(),
                        code: "invalid_goal_expr".into(),
                        message: e,
                        expected: "valid conjunction goal expression".into(),
                    })?
                    .satisfied
            }
            _ => conforms,
        };

        let (verdict, qual, next_gate) = if !conforms {
            let visible_subjects: BTreeSet<String> = sandbox_quads
                .iter()
                .filter_map(|q| match &q.s {
                    Term::NamedNode(sn) => Some(sn.0.clone()),
                    _ => None,
                })
                .collect();
            let details = op3
                .violations
                .iter()
                .map(|v| {
                    let hidden = filter_check.is_some()
                        && matches!(&v.focus_node, JsonTerm::Iri { value } if !visible_subjects.contains(value));
                    if hidden {
                        "redacted_shacl_violation".to_string()
                    } else {
                        v.message.clone()
                    }
                })
                .collect();
            (
                EpistemicVerdictStatus::RefutedOrInconsistent {
                    reason_code: "POST_INFERENCE_SHACL_VIOLATION".into(),
                    details,
                },
                QualificationLevel::L1OpenHypothesis,
                NextPromotionGate::Blocked,
            )
        } else if !goal_ok {
            (
                EpistemicVerdictStatus::UnknownUnobserved {
                    missing_premises: vec!["goal_not_yet_satisfied_in_sandbox".into()],
                },
                QualificationLevel::L1OpenHypothesis,
                NextPromotionGate::Blocked,
            )
        } else {
            let default_gate = match prop.change_slot {
                ExplorerChangeSlot::D0 | ExplorerChangeSlot::D1 => {
                    NextPromotionGate::RequiresAuthorizedLoCommitCas
                }
                ExplorerChangeSlot::D2Evid | ExplorerChangeSlot::D2Trans => {
                    NextPromotionGate::RequiresHoldoutAndEpochChangeProposal
                }
                ExplorerChangeSlot::D3 => NextPromotionGate::RequiresPrincipalGoalRatification,
            };
            if let Some(ref vspec) = prop.verification_spec {
                let prepared = prepare_ripple_verification_with_context(
                    vspec,
                    eff_epoch_quads,
                    &sandbox_quads,
                )
                .map_err(|e| LoError::BadRequest {
                    pointer: "/verification_spec".into(),
                    code: "invalid_verification_spec".into(),
                    message: e.to_string(),
                    expected: "valid OnlineRippleVerificationSpec".into(),
                })?;
                let base_receipt = EpistemicReceiptDto {
                    verdict: EpistemicVerdictStatus::ConditionallySupported {
                        unless_conditions: Vec::new(),
                        if_observed: prop.distinguishing_expectations.clone(),
                        covered_scope: Default::default(),
                    },
                    qualification_level: QualificationLevel::L2ConditionalWitness,
                    ..Default::default()
                };
                let (_rec, merged_receipt) = evaluate_ripple_candidate_verification_prepared(
                    &prop.proposal_id,
                    &adds,
                    &deletes,
                    prop.effective_cursor,
                    &prepared,
                    &base_receipt,
                )
                .map_err(|e| LoError::BadRequest {
                    pointer: "/verification_spec".into(),
                    code: "verification_failed".into(),
                    message: e.to_string(),
                    expected: "verifiable explorer proposal".into(),
                })?;
                let gate = match &merged_receipt.verdict {
                    EpistemicVerdictStatus::CertifiedInK => default_gate,
                    EpistemicVerdictStatus::ConditionallySupported {
                        unless_conditions, ..
                    } if !unless_conditions
                        .iter()
                        .any(|u| u.condition_id == "budget_truncation") =>
                    {
                        default_gate
                    }
                    _ => NextPromotionGate::Blocked,
                };
                (
                    merged_receipt.verdict,
                    merged_receipt.qualification_level,
                    gate,
                )
            } else {
                (
                    EpistemicVerdictStatus::ConditionallySupported {
                        unless_conditions: Vec::new(),
                        if_observed: prop.distinguishing_expectations.clone(),
                        covered_scope: Default::default(),
                    },
                    QualificationLevel::L2ConditionalWitness,
                    default_gate,
                )
            }
        };

        let raw_digest = compute_quads_digest(&merged_quads);
        let replay_digest = if raw_digest.starts_with("sha256:") {
            raw_digest
        } else {
            format!("sha256:{raw_digest}")
        };

        Ok(ExplorerEvaluationReceiptV1 {
            protocol: EXPLORER_PROTOCOL_V1.into(),
            proposal_id: prop.proposal_id.clone(),
            canonical_or_branch_mutated: false,
            firewall_decision: fw_decision,
            post_inference_shacl_conforms: conforms,
            shacl_violation_count: violation_count,
            goal_satisfied_in_sandbox: goal_ok,
            verdict,
            qualification_level: qual,
            replay_state_digest: replay_digest,
            next_promotion_gate: next_gate,
        })
    }
}
