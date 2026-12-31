use rena_lo_spi::AuthorityMode;
use rena_lo_verify::{
    derive_awaken_epistemic_receipt, evaluate_proposition, evaluate_ripple_candidate_verification,
    execute_online_verify, ActionChoice, ActionParamSpec, AgentObservation, AssumptionAtom,
    AwakenReceiptInputs, CallerAuthContext, ChallengeHistory, ChallengeNullKind, ChallengeWorld,
    ChangeSlot, CoverageObservationAxes, DependencyGraphModel, EpistemicVerdictStatus,
    FactoredEvalBudget, FirewallDecision, FrozenChallengeFamily, FrozenChallengeHistorySet,
    HostObserverSpec, L0SpanRecord, LedgerSnapshotRef, MechanismRecord, NotificationMessage,
    OnlineFiberCertInput, OnlineRippleAntiSelfLicensingSpec, OnlineRippleOpponentSpec,
    OnlineRipplePass2Spec, OnlineRippleVerificationSpec, OnlineVerifyRequest, OnlineVerifyResponse,
    OpponentStrategySpec, OpponentViolationCode, ParamDerivation, Pass2Budget,
    Pass2VerificationRequest, ProofPath, ProposalMutation, ProtectedCorePredicates, RuleDependency,
    ScheduledEvent, ScheduledEventKind, ScopeCoverageCredential, SpanPolarityCue,
    SparseEnsembleLedger, StepEnvelopeBudget, TieBreakPolicy, TransitionEvalRequest, VerifyError,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn full_coverage() -> ScopeCoverageCredential {
    ScopeCoverageCredential {
        closure_complete: true,
        covered_sources: BTreeSet::from(["src_main".to_string()]),
        covered_predicates: BTreeSet::from(["ex:settled".to_string()]),
        valid_from_cursor: 0,
        valid_until_cursor: Some(100),
        notes: Vec::new(),
    }
}

fn sample_span(
    span_id: u64,
    cursor: u64,
    scope: &str,
    text: &str,
    entities: &[&str],
    tags: &[&str],
    polarity: SpanPolarityCue,
) -> L0SpanRecord {
    L0SpanRecord {
        span_id,
        source_id: format!("src_{cursor}"),
        doc_version: "v1".to_string(),
        byte_start: (span_id - 1) * 64,
        byte_end: span_id * 64,
        chapter: cursor,
        cursor,
        auth_scope: scope.to_string(),
        sha256: format!("sha_{span_id:04}"),
        text: text.to_string(),
        entity_keys: entities.iter().map(|s| (*s).to_string()).collect(),
        event_tags: tags.iter().map(|s| (*s).to_string()).collect(),
        alias_bindings: BTreeMap::new(),
        handler: Some("h_west".to_string()),
        time_window: Some("tw_1".to_string()),
        descriptors: BTreeSet::new(),
        numeric_tokens: BTreeSet::new(),
        polarity,
        unresolved: false,
        confidence_bps: 9800,
    }
}

fn sample_history(
    hid: &str,
    secret_world: &str,
    notifs: Vec<NotificationMessage>,
) -> ChallengeHistory {
    ChallengeHistory {
        history_id: hid.to_string(),
        hidden_world_id: secret_world.to_string(),
        decision_time: 5,
        agent_id: "opp_1".to_string(),
        observations: vec![AgentObservation {
            time: 2,
            facts: BTreeMap::from([("patrol".to_string(), "gate_a".to_string())]),
        }],
        retained_memory: BTreeMap::from([("memo".to_string(), "gate_a".to_string())]),
        own_past_actions: vec!["wait".to_string()],
        notifications: notifs,
        common_knowledge: BTreeMap::from([("sector".to_string(), "alpha".to_string())]),
        available_actions: BTreeSet::from(["left".to_string(), "right".to_string()]),
    }
}

#[test]
fn online_verify_anti_self_licensing_and_fiber_tamper() {
    let protected = ProtectedCorePredicates {
        acceptance_predicates: BTreeSet::from(["sys:accept".to_string()]),
        ..ProtectedCorePredicates::default()
    };
    let graph = DependencyGraphModel {
        rules: vec![RuleDependency {
            rule_id: "r1".into(),
            head_predicates: BTreeSet::from(["sys:accept".into()]),
            positive_body_predicates: BTreeSet::from(["ex:bypassScore".into()]),
            negative_body_predicates: BTreeSet::new(),
        }],
        ..DependencyGraphModel::default()
    };
    let proposal = ProposalMutation {
        proposal_id: "p_bypass".into(),
        slot: ChangeSlot::DeltaMechEvidence,
        target_predicates_written: BTreeSet::from(["ex:bypassScore".into()]),
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: false,
        preconditions_met: true,
        resource_deducted: true,
        effective_cursor: 10,
        current_cursor: 8,
        distinguishing_expectations: vec!["d".into()],
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    };

    let resp = execute_online_verify(&OnlineVerifyRequest::AntiSelfLicensing {
        proposal: Box::new(proposal.clone()),
        protected: protected.clone(),
        dependency_graph: graph.clone(),
        fiber_certification: None,
    })
    .expect("firewall eval");
    match resp {
        OnlineVerifyResponse::AntiSelfLicensing {
            decision,
            backward_cone,
            passed,
            ..
        } => {
            assert!(!passed);
            assert!(backward_cone.predicates.contains("ex:bypassScore"));
            assert!(matches!(
                decision,
                FirewallDecision::Rejected { ref reason_code, .. } if reason_code == "SELF_LICENSING_VIOLATION"
            ));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    // Tampered challenge family omitting negative null world must fail closed with error
    let legal_proposal = ProposalMutation {
        target_predicates_written: BTreeSet::from(["ex:safeObs".into()]),
        ..proposal
    };
    let family = FrozenChallengeFamily {
        family_version: "kf-1".into(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_pos".into(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([("tok".into(), json!("ok"))]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_neg".into(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DuplicateOrRekey,
                latent_state: BTreeMap::from([("tok".into(), json!("ok"))]),
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([ChallengeNullKind::DuplicateOrRekey]),
    };
    let err = execute_online_verify(&OnlineVerifyRequest::AntiSelfLicensing {
        proposal: Box::new(legal_proposal),
        protected,
        dependency_graph: graph,
        fiber_certification: Some(Box::new(OnlineFiberCertInput {
            family,
            observer: HostObserverSpec {
                observer_version: "obs-1".into(),
                authorized_observable_fields: BTreeSet::from(["tok".into()]),
                acquirable_field_costs: BTreeMap::new(),
            },
            observed_record: BTreeMap::from([("tok".into(), json!("ok"))]),
            coverage: full_coverage(),
            depends_on_unverified_assumption: false,
            candidate_injected_fields: BTreeSet::from(["secret_tag".into()]),
            candidate_submitted_world_ids: Some(BTreeSet::from(["w_pos".into()])),
            candidate_extra_worlds: Vec::new(),
        })),
    })
    .expect_err("tampered challenge family must error");
    assert!(matches!(err, VerifyError::TamperedChallengeFamily(_)));
}

#[test]
fn online_verify_pass2_discrete_and_opponent_actions() {
    let spans = vec![
        sample_span(
            1,
            1,
            "public",
            "tx9 确认入账 settle",
            &["tx9"],
            &["settle"],
            SpanPolarityCue::Assertion,
        ),
        sample_span(
            2,
            2,
            "public",
            "注：tx9 实已冲正作废",
            &["tx9"],
            &["annotate"],
            SpanPolarityCue::Annotation,
        ),
    ];
    let pass2_resp = execute_online_verify(&OnlineVerifyRequest::Pass2Refutation {
        spans,
        request: Pass2VerificationRequest {
            claim_id: "cl_1".into(),
            auth: CallerAuthContext {
                caller_id: "host".into(),
                allowed_scopes: BTreeSet::from(["public".into()]),
                max_cursor: 10,
            },
            disjunctive_paths: vec![ProofPath::with_defaults(
                "p1",
                BTreeSet::from(["tx9".into()]),
            )],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".into()]),
            covered_predicates: BTreeSet::from(["settle".into()]),
        },
    })
    .expect("pass2 eval");
    match pass2_resp {
        OnlineVerifyResponse::Pass2Refutation { receipt, passed } => {
            assert!(!passed);
            assert!(matches!(
                receipt.verdict,
                EpistemicVerdictStatus::RefutedOrInconsistent { .. }
            ));
        }
        other => panic!("unexpected pass2 resp: {other:?}"),
    }

    let trans_resp = execute_online_verify(&OnlineVerifyRequest::DiscreteTransition {
        request: TransitionEvalRequest {
            initial_stock: 2,
            events: vec![
                ScheduledEvent {
                    event_id: "f1".into(),
                    tick: 1,
                    kind: ScheduledEventKind::Fulfill { amount: 2 },
                    cancelled: false,
                },
                ScheduledEvent {
                    event_id: "r1".into(),
                    tick: 2,
                    kind: ScheduledEventKind::Replenish { amount: 3 },
                    cancelled: false,
                },
                ScheduledEvent {
                    event_id: "d1".into(),
                    tick: 2,
                    kind: ScheduledEventKind::Deduct { amount: 2 },
                    cancelled: false,
                },
            ],
            tie_break: TieBreakPolicy::SplitBothBranches,
            budget: StepEnvelopeBudget::default(),
        },
    })
    .expect("transition eval");
    match trans_resp {
        OnlineVerifyResponse::DiscreteTransition { report } => {
            assert_eq!(report.branches.len(), 2);
            assert!(report.c2_flags.is_contingent());
            assert_eq!(report.min_shortfall, 0);
            assert_eq!(report.max_shortfall, 2);
        }
        other => panic!("unexpected trans resp: {other:?}"),
    }

    let frozen_set = FrozenChallengeHistorySet::new(
        "ch_online",
        "opp_1",
        vec![
            sample_history("h_l", "left", Vec::new()),
            sample_history("h_r", "right", Vec::new()),
        ],
    )
    .expect("freeze set");
    let choice = |a: &str| ActionChoice {
        action: a.into(),
        params: vec![ActionParamSpec {
            name: "s".into(),
            value: "alpha".into(),
            derivation: ParamDerivation::CommonKnowledgeConstant {
                key: "sector".into(),
            },
        }],
    };
    let clairvoyant = OpponentStrategySpec::Deterministic {
        per_history: BTreeMap::from([
            ("h_l".into(), choice("left")),
            ("h_r".into(), choice("right")),
        ]),
    };
    let opp_resp = execute_online_verify(&OnlineVerifyRequest::OpponentWitness {
        frozen_set,
        strategy: clairvoyant,
        assumption_tags: Vec::new(),
    })
    .expect("opponent eval");
    match opp_resp {
        OnlineVerifyResponse::OpponentWitness { report, passed } => {
            assert!(!passed);
            assert!(!report.accepted);
            assert!(report
                .violations
                .iter()
                .any(|v| v.code == OpponentViolationCode::IllegalClairvoyantOpponent));
        }
        other => panic!("unexpected opp resp: {other:?}"),
    }
}

#[test]
fn ripple_candidate_verification_pass2_off_vs_on_and_veto() {
    let base_receipt = derive_awaken_epistemic_receipt(&AwakenReceiptInputs {
        cursor: 5,
        schema_epoch: 1,
        has_active_epoch: true,
        scoped_actor: None,
        shacl_violations: &[],
        exposure_fanout_capped_count: 0,
        not_rules_suspended_by_fanout_cap: false,
        suspended_rule_iris: &[],
        proof_truncated: false,
        srl_compute_capped: false,
        ppr_beam_pruned: false,
        unscoped_naked_triples_skipped: 0,
        open_slot_count: 0,
        ablation_active: false,
        covered_sources: BTreeSet::new(),
        covered_predicates: BTreeSet::new(),
        factored_hypotheses: None,
    });
    assert_eq!(base_receipt.verdict, EpistemicVerdictStatus::CertifiedInK);

    let pass2_req = Pass2VerificationRequest {
        claim_id: "cl_r".into(),
        auth: CallerAuthContext {
            caller_id: "host".into(),
            allowed_scopes: BTreeSet::from(["public".into()]),
            max_cursor: 5,
        },
        disjunctive_paths: vec![ProofPath::with_defaults(
            "p1",
            BTreeSet::from(["e1".into()]),
        )],
        budget: Pass2Budget::default(),
        coverage_axes: CoverageObservationAxes::complete(),
        covered_sources: BTreeSet::from(["public".into()]),
        covered_predicates: BTreeSet::from(["ok".into()]),
    };
    let spans = vec![
        sample_span(
            1,
            1,
            "public",
            "e1 初始成立",
            &["e1"],
            &["ok"],
            SpanPolarityCue::Assertion,
        ),
        sample_span(
            2,
            2,
            "public",
            "e1 已遭 revoke",
            &["e1"],
            &["revoke"],
            SpanPolarityCue::Revocation,
        ),
    ];

    // Pass-2 OFF -> does not scan spans or veto
    let spec_off = OnlineRippleVerificationSpec {
        anti_self_licensing: None,
        pass2_refutation: Some(OnlineRipplePass2Spec {
            pass2_enabled: false,
            spans: spans.clone(),
            default_request: Some(pass2_req.clone()),
            per_candidate_requests: BTreeMap::new(),
        }),
        opponent_witness: None,
    };
    let (vr_off, er_off) = evaluate_ripple_candidate_verification(
        "c1",
        &BTreeSet::from(["ex:safe".to_string()]),
        5,
        &spec_off,
        &base_receipt,
    )
    .expect("eval off");
    assert!(!vr_off.vetoed);
    assert_eq!(vr_off.pass2_enabled, Some(false));
    assert!(vr_off.pass2_receipt.is_none());
    assert_eq!(er_off.verdict, EpistemicVerdictStatus::CertifiedInK);

    // Pass-2 ON -> catches revocation span and vetoes candidate
    let spec_on = OnlineRippleVerificationSpec {
        anti_self_licensing: None,
        pass2_refutation: Some(OnlineRipplePass2Spec {
            pass2_enabled: true,
            spans,
            default_request: Some(pass2_req),
            per_candidate_requests: BTreeMap::new(),
        }),
        opponent_witness: None,
    };
    let (vr_on, er_on) = evaluate_ripple_candidate_verification(
        "c1",
        &BTreeSet::from(["ex:safe".to_string()]),
        5,
        &spec_on,
        &base_receipt,
    )
    .expect("eval on");
    assert!(vr_on.vetoed);
    assert_eq!(vr_on.pass2_enabled, Some(true));
    assert!(vr_on.pass2_receipt.is_some());
    assert!(matches!(
        er_on.verdict,
        EpistemicVerdictStatus::RefutedOrInconsistent { .. }
    ));

    // Self-licensing firewall auto-built from candidate written predicates vetoes direct cone writes
    let spec_fw = OnlineRippleVerificationSpec {
        anti_self_licensing: Some(OnlineRippleAntiSelfLicensingSpec {
            protected: ProtectedCorePredicates {
                acceptance_predicates: BTreeSet::from(["ex:verdictAccepted".to_string()]),
                ..ProtectedCorePredicates::default()
            },
            dependency_graph: DependencyGraphModel::default(),
            candidate_proposals: BTreeMap::new(),
            candidate_fiber_certifications: BTreeMap::new(),
        }),
        pass2_refutation: None,
        opponent_witness: None,
    };
    let (vr_fw, er_fw) = evaluate_ripple_candidate_verification(
        "c_cheat",
        &BTreeSet::from(["ex:verdictAccepted".to_string()]),
        5,
        &spec_fw,
        &base_receipt,
    )
    .expect("eval fw");
    assert!(vr_fw.vetoed);
    assert!(matches!(
        er_fw.verdict,
        EpistemicVerdictStatus::RefutedOrInconsistent { ref reason_code, .. }
            if reason_code == "SELF_LICENSING_VIOLATION"
    ));

    // Opponent witness check with invalid clairvoyant strategy vetoes candidate
    let mut opp_frozen = FrozenChallengeHistorySet::new(
        "ch_rip",
        "opp_1",
        vec![
            sample_history("h_l", "left", Vec::new()),
            sample_history("h_r", "right", Vec::new()),
        ],
    )
    .expect("freeze");
    opp_frozen.histories[0]
        .available_actions
        .insert("left".into());
    let spec_opp = OnlineRippleVerificationSpec {
        anti_self_licensing: None,
        pass2_refutation: None,
        opponent_witness: Some(OnlineRippleOpponentSpec {
            frozen_set: opp_frozen,
            default_strategy: Some(OpponentStrategySpec::Deterministic {
                per_history: BTreeMap::from([
                    (
                        "h_l".into(),
                        ActionChoice {
                            action: "left".into(),
                            params: Vec::new(),
                        },
                    ),
                    (
                        "h_r".into(),
                        ActionChoice {
                            action: "right".into(),
                            params: Vec::new(),
                        },
                    ),
                ]),
            }),
            per_candidate_strategies: BTreeMap::new(),
            assumption_tags: Vec::new(),
        }),
    };
    let (vr_opp, _) = evaluate_ripple_candidate_verification(
        "c_opp",
        &BTreeSet::from(["ex:safe".to_string()]),
        5,
        &spec_opp,
        &base_receipt,
    )
    .expect("eval opp");
    assert!(vr_opp.vetoed);
}

#[test]
fn test_even_max_branches_truncation_marks_incomplete_and_not_must() {
    // 2 steps each splitting into 2 branches = 4 total theoretical paths; even max_branches=2 must mark truncated.
    let truncated_req = TransitionEvalRequest {
        initial_stock: 2,
        events: vec![
            ScheduledEvent {
                event_id: "r1".into(),
                tick: 1,
                kind: ScheduledEventKind::Replenish { amount: 2 },
                cancelled: false,
            },
            ScheduledEvent {
                event_id: "d1".into(),
                tick: 1,
                kind: ScheduledEventKind::Deduct { amount: 2 },
                cancelled: false,
            },
            ScheduledEvent {
                event_id: "r2".into(),
                tick: 2,
                kind: ScheduledEventKind::Replenish { amount: 2 },
                cancelled: false,
            },
            ScheduledEvent {
                event_id: "d2".into(),
                tick: 2,
                kind: ScheduledEventKind::Deduct { amount: 2 },
                cancelled: false,
            },
        ],
        tie_break: TieBreakPolicy::SplitBothBranches,
        budget: StepEnvelopeBudget {
            max_steps: 4,
            max_actions_per_step: 4,
            max_branches: 2,
        },
    };
    let resp = execute_online_verify(&OnlineVerifyRequest::DiscreteTransition {
        request: truncated_req,
    })
    .expect("discrete transition truncated");
    match resp {
        OnlineVerifyResponse::DiscreteTransition { report } => {
            assert!(
                !report.c2_flags.envelope_coverage_complete,
                "even max_branches=2 on 4-path transition must mark envelope_coverage_complete=false"
            );
            assert!(
                !report.c2_flags.is_must(),
                "truncated transition must NOT claim is_must()=true"
            );
            assert!(report.truncation_reason.is_some());
        }
        other => panic!("unexpected resp: {other:?}"),
    }

    // Exact non-truncated boundary: 1 step yielding 2 branches with max_branches=2 stays complete=true.
    let exact_req = TransitionEvalRequest {
        initial_stock: 2,
        events: vec![
            ScheduledEvent {
                event_id: "r1".into(),
                tick: 1,
                kind: ScheduledEventKind::Replenish { amount: 2 },
                cancelled: false,
            },
            ScheduledEvent {
                event_id: "d1".into(),
                tick: 1,
                kind: ScheduledEventKind::Deduct { amount: 2 },
                cancelled: false,
            },
        ],
        tie_break: TieBreakPolicy::SplitBothBranches,
        budget: StepEnvelopeBudget {
            max_steps: 4,
            max_actions_per_step: 4,
            max_branches: 2,
        },
    };
    let exact_resp =
        execute_online_verify(&OnlineVerifyRequest::DiscreteTransition { request: exact_req })
            .expect("discrete transition exact");
    match exact_resp {
        OnlineVerifyResponse::DiscreteTransition { report } => {
            assert!(report.c2_flags.envelope_coverage_complete);
            assert_eq!(report.branches.len(), 2);
        }
        other => panic!("unexpected resp: {other:?}"),
    }
}

#[test]
fn pass2_empty_spans_never_issues_certified_in_k() {
    let resp = execute_online_verify(&OnlineVerifyRequest::Pass2Refutation {
        spans: Vec::new(),
        request: Pass2VerificationRequest {
            claim_id: "cl_empty".into(),
            auth: CallerAuthContext {
                caller_id: "host".into(),
                allowed_scopes: BTreeSet::from(["public".into()]),
                max_cursor: 10,
            },
            disjunctive_paths: vec![ProofPath::with_defaults(
                "p1",
                BTreeSet::from(["tx_ghost".into()]),
            )],
            budget: Pass2Budget::default(),
            coverage_axes: CoverageObservationAxes::complete(),
            covered_sources: BTreeSet::from(["public".into()]),
            covered_predicates: BTreeSet::from(["settle".into()]),
        },
    })
    .expect("pass2 empty spans");
    match resp {
        OnlineVerifyResponse::Pass2Refutation { receipt, .. } => {
            assert_ne!(receipt.verdict, EpistemicVerdictStatus::CertifiedInK);
            assert!(!receipt.verdict.is_universal_assertion());
            match receipt.verdict {
                EpistemicVerdictStatus::ConditionallySupported {
                    unless_conditions,
                    covered_scope,
                    ..
                } => {
                    assert!(unless_conditions
                        .iter()
                        .any(|u| u.condition_id == "empty_span_corpus"));
                    assert!(!covered_scope.closure_complete);
                    assert!(covered_scope
                        .notes
                        .iter()
                        .any(|n| n == "scope_origin:caller_supplied"));
                }
                other => panic!("expected ConditionallySupported on empty spans, got {other:?}"),
            }
        }
        other => panic!("unexpected resp: {other:?}"),
    }
}

#[test]
fn fiber_none_submitted_world_ids_cannot_certify_in_k() {
    let family = FrozenChallengeFamily {
        family_version: "kf-pos".into(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_pos".into(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([("tok".into(), json!("ok"))]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_neg".into(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DuplicateOrRekey,
                latent_state: BTreeMap::from([("tok".into(), json!("alt"))]),
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([ChallengeNullKind::DuplicateOrRekey]),
    };
    let legal_proposal = ProposalMutation {
        proposal_id: "p_safe".into(),
        slot: ChangeSlot::DeltaFactObserved,
        target_predicates_written: BTreeSet::from(["ex:safeObs".into()]),
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: true,
        preconditions_met: true,
        resource_deducted: true,
        effective_cursor: 5,
        current_cursor: 5,
        distinguishing_expectations: Vec::new(),
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    };
    let resp = execute_online_verify(&OnlineVerifyRequest::AntiSelfLicensing {
        proposal: Box::new(legal_proposal),
        protected: ProtectedCorePredicates::default(),
        dependency_graph: DependencyGraphModel::default(),
        fiber_certification: Some(Box::new(OnlineFiberCertInput {
            family,
            observer: HostObserverSpec {
                observer_version: "obs-1".into(),
                authorized_observable_fields: BTreeSet::from(["tok".into()]),
                acquirable_field_costs: BTreeMap::new(),
            },
            observed_record: BTreeMap::from([("tok".into(), json!("ok"))]),
            coverage: full_coverage(),
            depends_on_unverified_assumption: false,
            candidate_injected_fields: BTreeSet::new(),
            candidate_submitted_world_ids: None,
            candidate_extra_worlds: Vec::new(),
        })),
    })
    .expect("fiber none submitted_world_ids");
    match resp {
        OnlineVerifyResponse::AntiSelfLicensing { fiber_report, .. } => {
            let report = fiber_report.expect("fiber report");
            assert_ne!(report.verdict, EpistemicVerdictStatus::CertifiedInK);
            assert!(!report.verdict.is_universal_assertion());
            match report.verdict {
                EpistemicVerdictStatus::ConditionallySupported {
                    unless_conditions,
                    covered_scope,
                    ..
                } => {
                    assert!(unless_conditions
                        .iter()
                        .any(|u| u.condition_id == "world_set_integrity_unverified"));
                    assert!(!covered_scope.closure_complete);
                    assert!(covered_scope
                        .notes
                        .iter()
                        .any(|n| n == "scope_origin:caller_supplied"));
                }
                other => panic!(
                    "expected ConditionallySupported when submitted_world_ids=None, got {other:?}"
                ),
            }
        }
        other => panic!("unexpected resp: {other:?}"),
    }
}

#[test]
fn factored_budget_is_clamped_by_server_hard_caps() {
    let huge = FactoredEvalBudget {
        max_active_mechanisms: 999_999,
        max_explicit_assumptions: 1_000_000,
        max_min_envs_per_prop: 1_000_000,
        max_env_records_per_req: 1_000_000,
        max_attempted_merges: 1_000_000_000,
        max_proof_nodes: 1_000_000,
        max_alloc_bytes: 1_000_000_000,
        max_elapsed_ms: 999_999,
    };
    let clamped = huge.clamped();
    assert!(clamped.max_active_mechanisms <= 64);
    assert!(clamped.max_explicit_assumptions <= 256);
    assert!(clamped.max_min_envs_per_prop <= 1024);
    assert!(clamped.max_env_records_per_req <= 4096);
    assert!(clamped.max_elapsed_ms <= 5_000);

    let mut ledger = SparseEnsembleLedger::new(LedgerSnapshotRef {
        ref_id: "canonical".into(),
        graph_generations: BTreeMap::new(),
        schema_epoch: 1,
        cursor: 1,
        authority_mode: AuthorityMode::Rena,
    });
    ledger
        .register_mechanism(MechanismRecord {
            mechanism_id: "m1".into(),
            version: "1".into(),
            valid_from_cursor: 0,
            description: "clamp test".into(),
            active: true,
        })
        .unwrap();
    for i in 0..300 {
        ledger
            .register_assumption(AssumptionAtom {
                id: format!("a_{i}"),
                source: "obs".into(),
                mechanism_id: Some("m1".into()),
                created_at_cursor: 1,
            })
            .unwrap();
    }
    let res = evaluate_proposition(&ledger, "Q", &huge);
    assert!(matches!(
        res.verdict,
        EpistemicVerdictStatus::TruncatedBudget { .. }
    ));
}

#[test]
fn ripple_tags_caller_supplied_including_empty_spans_pass2_receipt_and_extracts_base_quads() {
    use rena_lo_verify::{
        evaluate_ripple_candidate_verification_prepared, prepare_ripple_verification_with_context,
    };
    use rena_rdf::term::{Literal, NamedNode, Quad, Term};

    let base_quads = vec![Quad::triple(
        Term::NamedNode(NamedNode::new("urn:ex:aliasAccepted")),
        NamedNode::new("http://www.w3.org/2002/07/owl#sameAs"),
        Term::NamedNode(NamedNode::new("urn:ex:acceptedVerdict")),
    )];
    let cand_quad = Quad::triple(
        Term::NamedNode(NamedNode::new("urn:ex:Hero")),
        NamedNode::new("urn:ex:aliasAccepted"),
        Term::Literal(Literal {
            lexical: "yes".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    );
    let base_receipt = derive_awaken_epistemic_receipt(&AwakenReceiptInputs {
        cursor: 2,
        schema_epoch: 1,
        has_active_epoch: true,
        scoped_actor: Some("urn:ex:Hero"),
        shacl_violations: &[],
        exposure_fanout_capped_count: 0,
        not_rules_suspended_by_fanout_cap: false,
        suspended_rule_iris: &[],
        proof_truncated: false,
        srl_compute_capped: false,
        ppr_beam_pruned: false,
        unscoped_naked_triples_skipped: 0,
        open_slot_count: 0,
        ablation_active: false,
        covered_sources: BTreeSet::new(),
        covered_predicates: BTreeSet::new(),
        factored_hypotheses: None,
    });
    let spec = OnlineRippleVerificationSpec {
        anti_self_licensing: Some(OnlineRippleAntiSelfLicensingSpec {
            protected: ProtectedCorePredicates {
                acceptance_predicates: BTreeSet::from(["urn:ex:acceptedVerdict".to_string()]),
                ..ProtectedCorePredicates::default()
            },
            dependency_graph: DependencyGraphModel::default(),
            candidate_proposals: BTreeMap::new(),
            candidate_fiber_certifications: BTreeMap::from([(
                "c_honest".to_string(),
                OnlineFiberCertInput {
                    family: FrozenChallengeFamily {
                        family_version: "kf-1".into(),
                        worlds: vec![
                            ChallengeWorld {
                                world_id: "w_pos".into(),
                                hypothesis_holds: true,
                                null_kind: ChallengeNullKind::PositiveTarget,
                                latent_state: BTreeMap::from([("tok".into(), json!("ok"))]),
                                satisfies_verified_constraints: true,
                            },
                            ChallengeWorld {
                                world_id: "w_neg".into(),
                                hypothesis_holds: false,
                                null_kind: ChallengeNullKind::DuplicateOrRekey,
                                latent_state: BTreeMap::from([("tok".into(), json!("neg"))]),
                                satisfies_verified_constraints: true,
                            },
                        ],
                        mandatory_null_kinds: BTreeSet::from([ChallengeNullKind::DuplicateOrRekey]),
                    },
                    observer: HostObserverSpec {
                        observer_version: "obs-1".into(),
                        authorized_observable_fields: BTreeSet::from(["tok".into()]),
                        acquirable_field_costs: BTreeMap::new(),
                    },
                    observed_record: BTreeMap::from([("tok".into(), json!("ok"))]),
                    coverage: full_coverage(),
                    depends_on_unverified_assumption: false,
                    candidate_injected_fields: BTreeSet::new(),
                    candidate_submitted_world_ids: None,
                    candidate_extra_worlds: Vec::new(),
                },
            )]),
        }),
        pass2_refutation: Some(OnlineRipplePass2Spec {
            pass2_enabled: true,
            spans: Vec::new(),
            default_request: Some(Pass2VerificationRequest {
                claim_id: "cl_emp".into(),
                auth: CallerAuthContext {
                    caller_id: "host".into(),
                    allowed_scopes: BTreeSet::from(["public".into()]),
                    max_cursor: 2,
                },
                disjunctive_paths: vec![ProofPath::with_defaults(
                    "p1",
                    BTreeSet::from(["k1".into()]),
                )],
                budget: Pass2Budget::default(),
                coverage_axes: CoverageObservationAxes::complete(),
                covered_sources: BTreeSet::new(),
                covered_predicates: BTreeSet::new(),
            }),
            per_candidate_requests: BTreeMap::new(),
        }),
        opponent_witness: None,
    };
    let prepared = prepare_ripple_verification_with_context(&spec, &[], &base_quads).unwrap();
    let (vr_cheat, _) = evaluate_ripple_candidate_verification_prepared(
        "c_cheat",
        &[cand_quad],
        &[],
        2,
        &prepared,
        &base_receipt,
    )
    .unwrap();
    assert!(
        vr_cheat.vetoed,
        "base_quads owl:sameAs bridge must veto c_cheat"
    );

    let (vr_honest, er_honest) = evaluate_ripple_candidate_verification_prepared(
        "c_honest",
        &[],
        &[],
        2,
        &prepared,
        &base_receipt,
    )
    .unwrap();
    for v in [
        &vr_honest.fiber_report.unwrap().verdict,
        &vr_honest.pass2_receipt.unwrap().verdict,
        &er_honest.verdict,
    ] {
        match v {
            EpistemicVerdictStatus::ConditionallySupported { covered_scope, .. } => {
                assert!(!covered_scope.closure_complete);
                assert!(covered_scope
                    .notes
                    .iter()
                    .any(|n| n == "scope_origin:caller_supplied"));
            }
            other => {
                panic!("expected ConditionallySupported with caller_supplied note, got {other:?}")
            }
        }
    }
}

#[test]
fn ripple_extract_handles_filter_comparisons_without_oom_or_token_swallowing() {
    let srl = r#"
PREFIX rmeta:  <https://rena.xingdongweitu.com/meta#>
PREFIX roblig: <https://rena.xingdongweitu.com/packs/obligation-sla#>
PREFIX ex:     <https://example.org/guard#>
RULE { ?ob roblig:BreachedObligation ?trig } WHERE {
  ?ob roblig:PendingObligation ?trig ;
      roblig:openedAtCursor ?opened ;
      roblig:stalenessWindow ?win ;
      roblig:dueAtCursor ?due .
  <urn:rena:lo:clock> rmeta:cursor ?now .
  FILTER (?now >= (?opened + ?win))
  FILTER (?now > ?due)
  FILTER (?opened < ?due)
  ?ob ex:protectedSignal ?sig .
}
"#;
    let dep = rena_lo_verify::extract_srl_rule_dependency("ex:RuleFilterCmp", srl)
        .expect("must extract rule dependency cleanly without hanging or OOM");
    assert!(dep
        .head_predicates
        .contains("https://rena.xingdongweitu.com/packs/obligation-sla#BreachedObligation"));
    assert!(dep
        .positive_body_predicates
        .contains("https://rena.xingdongweitu.com/meta#cursor"));
    assert!(dep
        .positive_body_predicates
        .contains("https://example.org/guard#protectedSignal"));
}
