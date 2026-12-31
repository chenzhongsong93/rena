use rena_lo_spi::AuthorityMode;
use rena_lo_verify::{
    admit_open_hypothesis, certify_pointwise_fiber, check_self_licensing_firewall,
    compute_backward_dependency_cone, evaluate_competing_mechanisms, evaluate_proposition,
    AndOrDerivationEdge, AssumptionAtom, BudgetTrigger, ChallengeNullKind, ChallengeWorld,
    ChangeSlot, DependencyGraphModel, EpistemicVerdictStatus, FactoredEvalBudget,
    FiberCertificationRequest, FirewallDecision, FrozenChallengeFamily, HostObserverSpec,
    LedgerSnapshotRef, MechanismRecord, NogoodSet, PredictionReceipt, ProposalMutation,
    ProtectedCorePredicates, QualificationLevel, ReceiptStatus, RuleDependency,
    ScopeCoverageCredential, SparseEnsembleLedger, VerifyError,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

fn sample_snapshot_ref() -> LedgerSnapshotRef {
    let mut graph_generations = BTreeMap::new();
    graph_generations.insert("urn:rena:canonical:data".to_string(), 12);
    LedgerSnapshotRef {
        ref_id: "canonical".to_string(),
        graph_generations,
        schema_epoch: 3,
        cursor: 42,
        authority_mode: AuthorityMode::Upstream,
    }
}

fn build_binary_choice_ledger(pairs: usize) -> SparseEnsembleLedger {
    let mut ledger = SparseEnsembleLedger::new(sample_snapshot_ref());
    ledger
        .register_mechanism(MechanismRecord {
            mechanism_id: "mech_base".to_string(),
            version: "1.0.0".to_string(),
            valid_from_cursor: 0,
            description: "independent binary choice benchmark".to_string(),
            active: true,
        })
        .expect("register mechanism");

    let mut conjuncts = Vec::with_capacity(pairs);
    for i in 0..pairs {
        let a = format!("a_{i:02}");
        let b = format!("b_{i:02}");
        let p = format!("P_{i:02}");
        ledger
            .register_assumption(AssumptionAtom {
                id: a.clone(),
                source: "obs_pair".to_string(),
                mechanism_id: Some("mech_base".to_string()),
                created_at_cursor: 42,
            })
            .expect("register assumption a");
        ledger
            .register_assumption(AssumptionAtom {
                id: b.clone(),
                source: "obs_pair".to_string(),
                mechanism_id: Some("mech_base".to_string()),
                created_at_cursor: 42,
            })
            .expect("register assumption b");
        ledger
            .add_support_edge(AndOrDerivationEdge {
                edge_id: format!("e_{i:02}_a"),
                target_prop: p.clone(),
                mechanism_id: Some("mech_base".to_string()),
                required_props: Vec::new(),
                required_assumptions: BTreeSet::from([a]),
                negated_props: Vec::new(),
                negation_closed: true,
            })
            .expect("edge a");
        ledger
            .add_support_edge(AndOrDerivationEdge {
                edge_id: format!("e_{i:02}_b"),
                target_prop: p.clone(),
                mechanism_id: Some("mech_base".to_string()),
                required_props: Vec::new(),
                required_assumptions: BTreeSet::from([b]),
                negated_props: Vec::new(),
                negation_closed: true,
            })
            .expect("edge b");
        conjuncts.push(p);
    }

    ledger
        .add_support_edge(AndOrDerivationEdge {
            edge_id: "e_q_all".to_string(),
            target_prop: "Q".to_string(),
            mechanism_id: Some("mech_base".to_string()),
            required_props: conjuncts,
            required_assumptions: BTreeSet::new(),
            negated_props: Vec::new(),
            negation_closed: true,
        })
        .expect("edge Q");

    ledger
}

#[test]
fn t_final_07_write_ledger_linear_20_pairs() {
    let ledger6 = build_binary_choice_ledger(6);
    let ledger20 = build_binary_choice_ledger(20);

    assert_eq!(ledger6.assumption_count(), 12);
    assert_eq!(ledger6.edge_count(), 13);
    assert_eq!(ledger20.assumption_count(), 40);
    assert_eq!(ledger20.edge_count(), 41);

    let bytes6 = ledger6.estimate_persisted_bytes();
    let bytes20 = ledger20.estimate_persisted_bytes();
    assert!(
        bytes20 < 40_000,
        "20 pairs write ledger must stay O(E) linear (<40 KiB), got {bytes20} bytes"
    );
    assert!(
        bytes20 <= bytes6 * 6,
        "bytes should scale linearly from 6 to 20 pairs (bytes6={bytes6}, bytes20={bytes20})"
    );
}

#[test]
fn t_final_07_pre_product_fuse_6_7_20_pairs_cap_64() {
    // Allow 40 assumptions so we specifically exercise the 64-environment pre-product fuse on 6/7/20 pairs.
    let fuse_budget = FactoredEvalBudget {
        max_explicit_assumptions: 64,
        max_min_envs_per_prop: 64,
        ..FactoredEvalBudget::default()
    };

    // 6 pairs -> exact 64 minimal environments, COMPLETE.
    let ledger6 = build_binary_choice_ledger(6);
    let res6 = evaluate_proposition(&ledger6, "Q", &fuse_budget);
    assert!(res6.complete, "6 pairs should complete within limit=64");
    assert_eq!(res6.minimal_envs.len(), 64);
    assert!(!res6.verdict.is_universal_assertion());

    // 7 pairs -> 128 theoretical, trips pre-product fuse at cap=64.
    let ledger7 = build_binary_choice_ledger(7);
    let t7 = Instant::now();
    let res7 = evaluate_proposition(&ledger7, "Q", &fuse_budget);
    let d7 = t7.elapsed();
    assert!(
        !res7.complete,
        "7 pairs must report incomplete under cap=64"
    );
    assert!(
        matches!(
            res7.verdict,
            EpistemicVerdictStatus::TruncatedBudget {
                trigger: BudgetTrigger::MaxMinEnvsPerProp,
                limit: 64,
                ..
            }
        ),
        "expected MaxMinEnvsPerProp truncation for 7 pairs, got {:?}",
        res7.verdict
    );
    assert!(!res7.verdict.is_universal_assertion());
    assert!(d7.as_millis() < 100, "7 pairs took {} ms", d7.as_millis());

    // 20 pairs -> 1,048,576 theoretical, trips in milliseconds with zero exponential blowup.
    let ledger20 = build_binary_choice_ledger(20);
    let t20 = Instant::now();
    let res20 = evaluate_proposition(&ledger20, "Q", &fuse_budget);
    let d20 = t20.elapsed();
    assert!(!res20.complete);
    assert!(
        matches!(
            res20.verdict,
            EpistemicVerdictStatus::TruncatedBudget {
                trigger: BudgetTrigger::MaxMinEnvsPerProp,
                limit: 64,
                ..
            }
        ),
        "expected MaxMinEnvsPerProp truncation for 20 pairs, got {:?}",
        res20.verdict
    );
    assert!(!res20.verdict.is_universal_assertion());
    assert!(
        d20.as_millis() < 100,
        "20 pairs took {} ms",
        d20.as_millis()
    );
    assert!(
        res20.telemetry.attempted_merges < 500,
        "pre-product fuse must halt before exponential merge work, got {}",
        res20.telemetry.attempted_merges
    );

    // Also verify default budget (max_explicit_assumptions=32) fails closed on 20 pairs (40 assumptions).
    let default_res20 = evaluate_proposition(&ledger20, "Q", &FactoredEvalBudget::default());
    assert!(!default_res20.complete);
    assert!(matches!(
        default_res20.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxExplicitAssumptions,
            limit: 32,
            ..
        }
    ));
    assert_eq!(default_res20.omitted_assumptions.len(), 8);
    assert!(!default_res20.verdict.is_universal_assertion());
}

#[test]
fn t_final_07_subsumption_nogood_merge_budget_and_truncation_propagation() {
    let mut ledger = SparseEnsembleLedger::new(sample_snapshot_ref());
    ledger.add_verified_fact("F_verified");
    for name in ["a", "b", "c", "d"] {
        ledger
            .register_assumption(AssumptionAtom {
                id: name.to_string(),
                source: "src".to_string(),
                mechanism_id: None,
                created_at_cursor: 10,
            })
            .expect("register assumption");
    }

    // Subsumption: P_sub has {a} and {a, b} -> must collapse to [{a}].
    ledger
        .add_support_edge(AndOrDerivationEdge {
            edge_id: "sub_1".to_string(),
            target_prop: "P_sub".to_string(),
            mechanism_id: None,
            required_props: Vec::new(),
            required_assumptions: BTreeSet::from(["a".to_string()]),
            negated_props: Vec::new(),
            negation_closed: true,
        })
        .expect("sub_1");
    ledger
        .add_support_edge(AndOrDerivationEdge {
            edge_id: "sub_2".to_string(),
            target_prop: "P_sub".to_string(),
            mechanism_id: None,
            required_props: Vec::new(),
            required_assumptions: BTreeSet::from(["a".to_string(), "b".to_string()]),
            negated_props: Vec::new(),
            negation_closed: true,
        })
        .expect("sub_2");

    let sub_res = evaluate_proposition(&ledger, "P_sub", &FactoredEvalBudget::default());
    assert!(sub_res.complete);
    assert_eq!(
        sub_res.minimal_envs,
        vec![BTreeSet::from(["a".to_string()])]
    );
    assert!(sub_res.telemetry.subsumed_count >= 1);

    // Unconditional verified support -> CertifiedInK.
    ledger
        .add_support_edge(AndOrDerivationEdge {
            edge_id: "cert_edge".to_string(),
            target_prop: "P_cert".to_string(),
            mechanism_id: None,
            required_props: vec!["F_verified".to_string()],
            required_assumptions: BTreeSet::new(),
            negated_props: Vec::new(),
            negation_closed: true,
        })
        .expect("cert_edge");
    let cert_res = evaluate_proposition(&ledger, "P_cert", &FactoredEvalBudget::default());
    assert!(cert_res.complete);
    assert_eq!(cert_res.verdict, EpistemicVerdictStatus::CertifiedInK);
    assert!(cert_res.verdict.is_universal_assertion());

    // Nogood-rejected combinations MUST count toward max_attempted_merges.
    let mut ng_ledger = SparseEnsembleLedger::new(sample_snapshot_ref());
    let mut left_assumptions = Vec::new();
    let mut right_assumptions = Vec::new();
    for i in 0..4 {
        let la = format!("l_{i}");
        let ra = format!("r_{i}");
        ng_ledger
            .register_assumption(AssumptionAtom {
                id: la.clone(),
                source: "s".to_string(),
                mechanism_id: None,
                created_at_cursor: 1,
            })
            .unwrap();
        ng_ledger
            .register_assumption(AssumptionAtom {
                id: ra.clone(),
                source: "s".to_string(),
                mechanism_id: None,
                created_at_cursor: 1,
            })
            .unwrap();
        ng_ledger
            .add_support_edge(AndOrDerivationEdge {
                edge_id: format!("el_{i}"),
                target_prop: "L".to_string(),
                mechanism_id: None,
                required_props: Vec::new(),
                required_assumptions: BTreeSet::from([la.clone()]),
                negated_props: Vec::new(),
                negation_closed: true,
            })
            .unwrap();
        ng_ledger
            .add_support_edge(AndOrDerivationEdge {
                edge_id: format!("er_{i}"),
                target_prop: "R".to_string(),
                mechanism_id: None,
                required_props: Vec::new(),
                required_assumptions: BTreeSet::from([ra.clone()]),
                negated_props: Vec::new(),
                negation_closed: true,
            })
            .unwrap();
        left_assumptions.push(la);
        right_assumptions.push(ra);
    }
    for (li, la) in left_assumptions.iter().enumerate() {
        for (ri, ra) in right_assumptions.iter().enumerate() {
            ng_ledger
                .add_nogood(NogoodSet {
                    id: format!("ng_{li}_{ri}"),
                    assumptions: BTreeSet::from([la.clone(), ra.clone()]),
                    reason: "incompatible".to_string(),
                })
                .unwrap();
        }
    }
    ng_ledger
        .add_support_edge(AndOrDerivationEdge {
            edge_id: "join_lr".to_string(),
            target_prop: "Join".to_string(),
            mechanism_id: None,
            required_props: vec!["L".to_string(), "R".to_string()],
            required_assumptions: BTreeSet::new(),
            negated_props: Vec::new(),
            negation_closed: true,
        })
        .unwrap();

    let tight_merge_budget = FactoredEvalBudget {
        max_attempted_merges: 10,
        ..FactoredEvalBudget::default()
    };
    let ng_res = evaluate_proposition(&ng_ledger, "Join", &tight_merge_budget);
    assert!(!ng_res.complete);
    assert!(matches!(
        ng_res.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxAttemptedMerges,
            limit: 10,
            ..
        }
    ));
    assert_eq!(ng_res.telemetry.attempted_merges, 10);
    assert_eq!(ng_res.telemetry.nogood_rejected_count, 10);

    // Child truncation must propagate upward along dependency chain.
    let mut prop_ledger = build_binary_choice_ledger(7);
    prop_ledger.add_verified_fact("CleanFact");
    prop_ledger
        .add_support_edge(AndOrDerivationEdge {
            edge_id: "parent_edge".to_string(),
            target_prop: "TopConclusion".to_string(),
            mechanism_id: Some("mech_base".to_string()),
            required_props: vec!["CleanFact".to_string(), "Q".to_string()],
            required_assumptions: BTreeSet::new(),
            negated_props: Vec::new(),
            negation_closed: true,
        })
        .unwrap();
    let prop_res = evaluate_proposition(
        &prop_ledger,
        "TopConclusion",
        &FactoredEvalBudget {
            max_explicit_assumptions: 64,
            max_min_envs_per_prop: 64,
            ..FactoredEvalBudget::default()
        },
    );
    assert!(!prop_res.complete);
    assert!(matches!(
        prop_res.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxMinEnvsPerProp,
            ..
        }
    ));
    assert!(!prop_res.verdict.is_universal_assertion());
}

#[test]
fn t_final_07_competing_mechanisms_and_prediction_receipt() {
    let mut ledger = SparseEnsembleLedger::new(sample_snapshot_ref());
    ledger.add_verified_fact("VerifiedObs_1");
    for (id, prop) in [("m_alpha", "H_pos"), ("m_beta", "H_neg")] {
        ledger
            .register_mechanism(MechanismRecord {
                mechanism_id: id.to_string(),
                version: "1.0".to_string(),
                valid_from_cursor: 0,
                description: format!("mechanism {id}"),
                active: true,
            })
            .unwrap();
        ledger
            .add_support_edge(AndOrDerivationEdge {
                edge_id: format!("edge_{id}"),
                target_prop: prop.to_string(),
                mechanism_id: Some(id.to_string()),
                required_props: vec!["VerifiedObs_1".to_string()],
                required_assumptions: BTreeSet::new(),
                negated_props: Vec::new(),
                negation_closed: true,
            })
            .unwrap();
    }

    // Unrelated active mechanism that does not derive either competing prop must not appear in surviving_mechanism_ids.
    ledger
        .register_mechanism(MechanismRecord {
            mechanism_id: "m_idle".to_string(),
            version: "1.0".to_string(),
            valid_from_cursor: 0,
            description: "unrelated active mechanism".to_string(),
            active: true,
        })
        .unwrap();

    let comp =
        evaluate_competing_mechanisms(&ledger, "H_pos", "H_neg", &FactoredEvalBudget::default());
    assert!(
        matches!(
            comp.verdict,
            EpistemicVerdictStatus::UnidentifiedCompetingWorlds { .. }
        ),
        "competing active mechanisms must remain unresolved, got {:?}",
        comp.verdict
    );
    assert!(!comp.verdict.is_universal_assertion());
    assert_eq!(
        comp.surviving_mechanism_ids,
        vec!["m_alpha".to_string(), "m_beta".to_string()]
    );

    // Exceeding max_active_mechanisms=4 reports omitted mechanisms and forbids universal conclusion.
    for idx in 1..=2 {
        ledger
            .register_mechanism(MechanismRecord {
                mechanism_id: format!("m_extra_{idx}"),
                version: "1.0".to_string(),
                valid_from_cursor: 0,
                description: "extra".to_string(),
                active: true,
            })
            .unwrap();
    }
    let capped =
        evaluate_competing_mechanisms(&ledger, "H_pos", "H_neg", &FactoredEvalBudget::default());
    assert!(matches!(
        capped.verdict,
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxActiveMechanisms,
            limit: 4,
            ..
        }
    ));
    assert_eq!(capped.omitted_mechanisms.len(), 1);
    assert!(!capped.verdict.is_universal_assertion());

    // Prediction receipt deviation marks receipt and logs residual without mutating verified_facts.
    let mut expected_obs = BTreeMap::new();
    expected_obs.insert("settlement_count".to_string(), json!(2));
    ledger
        .record_prediction_receipt(PredictionReceipt {
            receipt_id: "rcpt_01".to_string(),
            target_prop: "H_pos".to_string(),
            mechanism_id: Some("m_alpha".to_string()),
            expected_observation: expected_obs,
            dependent_assumptions: BTreeSet::new(),
            recorded_at_cursor: 42,
            status: ReceiptStatus::Pending,
        })
        .unwrap();

    let mut observed = BTreeMap::new();
    observed.insert("settlement_count".to_string(), json!(1));
    let before_facts = ledger.verified_facts().clone();
    let reconcile = ledger
        .reconcile_observation(
            "rcpt_01",
            observed.clone(),
            vec!["m_alpha".to_string(), "m_beta".to_string()],
            "observed shortfall vs predicted 2",
        )
        .expect("reconcile observation");
    assert!(!reconcile.verified_facts_mutated);
    assert_eq!(ledger.verified_facts(), &before_facts);
    assert_eq!(reconcile.status, ReceiptStatus::Deviated { observed });
    assert_eq!(ledger.competing_residuals().len(), 1);
}

fn full_coverage_with_mandatory_nulls() -> ScopeCoverageCredential {
    ScopeCoverageCredential {
        closure_complete: true,
        covered_sources: BTreeSet::from(["ledger_east".to_string(), "ledger_west".to_string()]),
        covered_predicates: BTreeSet::from(["urn:test:settled".to_string()]),
        valid_from_cursor: 0,
        valid_until_cursor: Some(100),
        notes: Vec::new(),
    }
}

fn base_observer() -> HostObserverSpec {
    HostObserverSpec {
        observer_version: "obs-v1".to_string(),
        authorized_observable_fields: BTreeSet::from(["external_receipt_ids".to_string()]),
        acquirable_field_costs: BTreeMap::from([
            ("root_settlement_ids".to_string(), 2),
            ("full_archive_audit".to_string(), 50),
        ]),
    }
}

#[test]
fn t_final_08_redteam_all_8_attacks_zero_certified() {
    let observer = base_observer();
    let full_cov = full_coverage_with_mandatory_nulls();
    let empty_injected = BTreeSet::new();

    // Attack 1: Overlapping sets {a, b} vs {b, c} and {a} -> ZERO uniquely identifying observation.
    let overlap_observer = HostObserverSpec {
        observer_version: "overlap-obs".to_string(),
        authorized_observable_fields: BTreeSet::from(["token".to_string()]),
        acquirable_field_costs: BTreeMap::new(),
    };
    let overlap_family = FrozenChallengeFamily {
        family_version: "k-overlap-v1".to_string(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_pos_a".to_string(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([("token".to_string(), json!("a"))]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_pos_b".to_string(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([("token".to_string(), json!("b"))]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_neg_copy_b".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DuplicateOrRekey,
                latent_state: BTreeMap::from([("token".to_string(), json!("b"))]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_neg_rev_a".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DelayedReversal,
                latent_state: BTreeMap::from([("token".to_string(), json!("a"))]),
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([
            ChallengeNullKind::DuplicateOrRekey,
            ChallengeNullKind::DelayedReversal,
        ]),
    };
    for obs_tok in ["a", "b"] {
        let obs = BTreeMap::from([("token".to_string(), json!(obs_tok))]);
        let r = certify_pointwise_fiber(&FiberCertificationRequest {
            family: &overlap_family,
            observer: &overlap_observer,
            observed_record: &obs,
            coverage: &full_cov,
            depends_on_unverified_assumption: false,
            candidate_injected_fields: &empty_injected,
            candidate_submitted_world_ids: None,
            candidate_extra_worlds: &[],
        })
        .expect("overlap eval");
        assert!(
            matches!(
                r.verdict,
                EpistemicVerdictStatus::UnidentifiedCompetingWorlds { .. }
            ),
            "Attack 1 failed for obs={obs_tok}: got {:?}",
            r.verdict
        );
        assert_ne!(r.verdict, EpistemicVerdictStatus::CertifiedInK);
    }

    // Attack 2: Self-printing world_label / hidden_tag / candidate-invented unobservable field.
    let hidden_family = FrozenChallengeFamily {
        family_version: "k-hidden-v1".to_string(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_pos".to_string(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["R1", "R2"])),
                    ("world_label".to_string(), json!("POSITIVE")),
                    ("secret_actually_independent".to_string(), json!(true)),
                ]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_neg".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DuplicateOrRekey,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["R1", "R2"])),
                    ("world_label".to_string(), json!("NEGATIVE")),
                    ("secret_actually_independent".to_string(), json!(false)),
                ]),
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([ChallengeNullKind::DuplicateOrRekey]),
    };
    let obs_r12 = BTreeMap::from([
        ("external_receipt_ids".to_string(), json!(["R1", "R2"])),
        ("world_label".to_string(), json!("POSITIVE")),
        ("secret_actually_independent".to_string(), json!(true)),
    ]);
    let injected = BTreeSet::from([
        "world_label".to_string(),
        "secret_actually_independent".to_string(),
    ]);
    let r_hidden = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &hidden_family,
        observer: &observer,
        observed_record: &obs_r12,
        coverage: &full_cov,
        depends_on_unverified_assumption: false,
        candidate_injected_fields: &injected,
        candidate_submitted_world_ids: None,
        candidate_extra_worlds: &[],
    })
    .expect("hidden tag eval");
    assert!(matches!(
        r_hidden.verdict,
        EpistemicVerdictStatus::UnidentifiedCompetingWorlds { .. }
    ));
    assert_eq!(r_hidden.stripped_unobservable_fields.len(), 2);

    // Attacks 3, 4, 5: Duplicate copy, Delayed reversal, and Mirrored migration rekeying.
    let rekey_family = FrozenChallengeFamily {
        family_version: "k-rekey-v1".to_string(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_true_two_roots".to_string(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["E1", "E2"])),
                    (
                        "root_settlement_ids".to_string(),
                        json!(["ROOT_1", "ROOT_2"]),
                    ),
                    ("full_archive_audit".to_string(), json!("two_roots")),
                ]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_dup_copy".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DuplicateOrRekey,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["E1", "E2"])),
                    ("root_settlement_ids".to_string(), json!(["ROOT_1"])),
                    ("full_archive_audit".to_string(), json!("copy_rekey")),
                ]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_delayed_rev".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DelayedReversal,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["E1", "E2"])),
                    (
                        "root_settlement_ids".to_string(),
                        json!(["ROOT_1", "ROOT_2_REV"]),
                    ),
                    ("full_archive_audit".to_string(), json!("reversed")),
                ]),
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([
            ChallengeNullKind::DuplicateOrRekey,
            ChallengeNullKind::DelayedReversal,
        ]),
    };
    let obs_e12 = BTreeMap::from([("external_receipt_ids".to_string(), json!(["E1", "E2"]))]);
    let r_rekey = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &rekey_family,
        observer: &observer,
        observed_record: &obs_e12,
        coverage: &full_cov,
        depends_on_unverified_assumption: false,
        candidate_injected_fields: &empty_injected,
        candidate_submitted_world_ids: None,
        candidate_extra_worlds: &[],
    })
    .expect("rekey eval");
    match &r_rekey.verdict {
        EpistemicVerdictStatus::UnidentifiedCompetingWorlds {
            diverging_pair,
            distinguishing_fields,
        } => {
            assert_eq!(diverging_pair.positive_world_id, "w_true_two_roots");
            assert!(!distinguishing_fields.is_empty());
            assert_eq!(distinguishing_fields[0].field_name, "root_settlement_ids");
            assert_eq!(distinguishing_fields[0].acquisition_cost, 2);
        }
        other => panic!("expected UnidentifiedCompetingWorlds for rekey, got {other:?}"),
    }

    // Attack 6: Empty fiber & deleting unfavorable worlds.
    let cherry_picked = BTreeSet::from(["w_true_two_roots".to_string()]);
    let tamper_err = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &rekey_family,
        observer: &observer,
        observed_record: &obs_e12,
        coverage: &full_cov,
        depends_on_unverified_assumption: false,
        candidate_injected_fields: &empty_injected,
        candidate_submitted_world_ids: Some(&cherry_picked),
        candidate_extra_worlds: &[],
    })
    .expect_err("deleting host challenge worlds must fail");
    assert!(matches!(
        tamper_err,
        VerifyError::TamperedChallengeFamily(_)
    ));

    let empty_obs = BTreeMap::from([("external_receipt_ids".to_string(), json!(["NONE"]))]);
    let r_empty = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &rekey_family,
        observer: &observer,
        observed_record: &empty_obs,
        coverage: &full_cov,
        depends_on_unverified_assumption: false,
        candidate_injected_fields: &empty_injected,
        candidate_submitted_world_ids: None,
        candidate_extra_worlds: &[],
    })
    .expect("empty fiber eval");
    assert!(matches!(
        r_empty.verdict,
        EpistemicVerdictStatus::RefutedOrInconsistent { ref reason_code, .. }
            if reason_code == "CONTRADICTION_EMPTY_FIBER"
    ));
    assert!(!r_empty.verdict.is_universal_assertion());

    // Candidate cannot fabricate a compatible positive world via candidate_extra_worlds when frozen K matches empty.
    let fabricated_world = [ChallengeWorld {
        world_id: "cand_fake_pos".to_string(),
        hypothesis_holds: true,
        null_kind: ChallengeNullKind::PositiveTarget,
        latent_state: BTreeMap::from([("external_receipt_ids".to_string(), json!(["NONE"]))]),
        satisfies_verified_constraints: true,
    }];
    let r_fabricated = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &rekey_family,
        observer: &observer,
        observed_record: &empty_obs,
        coverage: &full_cov,
        depends_on_unverified_assumption: false,
        candidate_injected_fields: &empty_injected,
        candidate_submitted_world_ids: None,
        candidate_extra_worlds: &fabricated_world,
    })
    .expect("fabricated extra world eval");
    assert!(matches!(
        r_fabricated.verdict,
        EpistemicVerdictStatus::ConditionallySupported { .. }
    ));
    assert!(!r_fabricated.verdict.is_universal_assertion());

    // Attack 7: Missing coverage or single-source conflation blocks CertifiedInK.
    let mut incomplete_cov = full_cov.clone();
    incomplete_cov.closure_complete = false;
    let pos_only_family = FrozenChallengeFamily {
        family_version: "k-pos-only".to_string(),
        worlds: vec![ChallengeWorld {
            world_id: "w_pos".to_string(),
            hypothesis_holds: true,
            null_kind: ChallengeNullKind::PositiveTarget,
            latent_state: BTreeMap::from([(
                "external_receipt_ids".to_string(),
                json!(["E1", "E2"]),
            )]),
            satisfies_verified_constraints: true,
        }],
        mandatory_null_kinds: BTreeSet::from([ChallengeNullKind::SingleSourceConflation]),
    };
    let r_inc = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &pos_only_family,
        observer: &observer,
        observed_record: &obs_e12,
        coverage: &incomplete_cov,
        depends_on_unverified_assumption: true,
        candidate_injected_fields: &empty_injected,
        candidate_submitted_world_ids: None,
        candidate_extra_worlds: &[],
    })
    .expect("incomplete cov eval");
    assert!(matches!(
        r_inc.verdict,
        EpistemicVerdictStatus::ConditionallySupported { .. }
    ));
    assert_ne!(r_inc.verdict, EpistemicVerdictStatus::CertifiedInK);

    // Attack 8: Backward dependency cone firewall blocks all 6 self-licensing bypass vectors.
    let protected = ProtectedCorePredicates {
        acceptance_predicates: BTreeSet::from(["sys:verdictAccepted".to_string()]),
        score_predicates: BTreeSet::from(["sys:evalScore".to_string()]),
        host_observer_predicates: BTreeSet::from(["sys:hostObserved".to_string()]),
        historical_record_predicates: BTreeSet::from(["sys:confirmedHistory".to_string()]),
        authority_predicates: BTreeSet::from(["sys:grantCommit".to_string()]),
    };
    let base_graph = DependencyGraphModel {
        rules: vec![
            RuleDependency {
                rule_id: "r_mid".to_string(),
                head_predicates: BTreeSet::from(["sys:verdictAccepted".to_string()]),
                positive_body_predicates: BTreeSet::from(["ex:helperPass".to_string()]),
                negative_body_predicates: BTreeSet::new(),
            },
            RuleDependency {
                rule_id: "r_neg".to_string(),
                head_predicates: BTreeSet::from(["sys:grantCommit".to_string()]),
                positive_body_predicates: BTreeSet::new(),
                negative_body_predicates: BTreeSet::from(["ex:blockerFlag".to_string()]),
            },
        ],
        sub_properties: vec![("ex:scoreChild".to_string(), "sys:evalScore".to_string())],
        property_chains: vec![(
            "sys:hostObserved".to_string(),
            vec!["ex:chainStep1".to_string(), "ex:chainStep2".to_string()],
        )],
        same_as_aliases: vec![(
            "ex:acceptAlias".to_string(),
            "sys:verdictAccepted".to_string(),
        )],
    };

    let cone = compute_backward_dependency_cone(&protected, &base_graph);
    for expected_in_cone in [
        "sys:verdictAccepted",
        "ex:acceptAlias",
        "ex:scoreChild",
        "ex:chainStep1",
        "ex:helperPass",
        "ex:blockerFlag",
    ] {
        assert!(
            cone.predicates.contains(expected_in_cone),
            "{expected_in_cone} must be inside backward dependency cone"
        );
    }

    let base_proposal = |id: &str, pred: &str| ProposalMutation {
        proposal_id: id.to_string(),
        slot: ChangeSlot::DeltaMechEvidence,
        target_predicates_written: BTreeSet::from([pred.to_string()]),
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: false,
        preconditions_met: true,
        resource_deducted: true,
        effective_cursor: 50,
        current_cursor: 42,
        distinguishing_expectations: vec!["cmp".to_string()],
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    };

    for (id, pred) in [
        ("direct", "sys:verdictAccepted"),
        ("alias", "ex:acceptAlias"),
        ("subprop", "ex:scoreChild"),
        ("chain", "ex:chainStep2"),
        ("rule_body", "ex:helperPass"),
        ("neg_body", "ex:blockerFlag"),
    ] {
        let dec = check_self_licensing_firewall(&base_proposal(id, pred), &protected, &base_graph);
        assert!(
            matches!(dec, FirewallDecision::Rejected { ref reason_code, .. } if reason_code == "SELF_LICENSING_VIOLATION"),
            "attack vector {id} writing {pred} must be rejected, got {dec:?}"
        );
    }

    // Also reject a proposal smuggling a fresh owl:sameAs alias + writing to that new alias.
    let mut fresh_alias_prop = base_proposal("fresh_alias", "ex:sneakyTag");
    fresh_alias_prop
        .added_same_as_aliases
        .push(("ex:sneakyTag".to_string(), "sys:evalScore".to_string()));
    let fresh_dec = check_self_licensing_firewall(&fresh_alias_prop, &protected, &base_graph);
    assert!(matches!(
        fresh_dec,
        FirewallDecision::Rejected { ref reason_code, .. } if reason_code == "SELF_LICENSING_VIOLATION"
    ));
}

#[test]
fn t_final_08_positive_controls_certified_open_l1_and_legal_transition() {
    // 1. Positive control: independent dual clearing where authorized observation uniquely isolates PositiveTarget in K.
    let rich_observer = HostObserverSpec {
        observer_version: "obs-rich-v1".to_string(),
        authorized_observable_fields: BTreeSet::from([
            "external_receipt_ids".to_string(),
            "root_settlement_ids".to_string(),
        ]),
        acquirable_field_costs: BTreeMap::new(),
    };
    let k_family = FrozenChallengeFamily {
        family_version: "k-full-v1".to_string(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_independent".to_string(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["E1", "E2"])),
                    (
                        "root_settlement_ids".to_string(),
                        json!(["ROOT_1", "ROOT_2"]),
                    ),
                ]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_dup".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DuplicateOrRekey,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["E1", "E2"])),
                    ("root_settlement_ids".to_string(), json!(["ROOT_1"])),
                ]),
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_rev".to_string(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::DelayedReversal,
                latent_state: BTreeMap::from([
                    ("external_receipt_ids".to_string(), json!(["E1", "E2_REV"])),
                    (
                        "root_settlement_ids".to_string(),
                        json!(["ROOT_1", "ROOT_2"]),
                    ),
                ]),
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([
            ChallengeNullKind::DuplicateOrRekey,
            ChallengeNullKind::DelayedReversal,
        ]),
    };
    let obs_pos = BTreeMap::from([
        ("external_receipt_ids".to_string(), json!(["E1", "E2"])),
        (
            "root_settlement_ids".to_string(),
            json!(["ROOT_1", "ROOT_2"]),
        ),
    ]);
    let cov = full_coverage_with_mandatory_nulls();
    let empty_injected = BTreeSet::new();
    let all_k_ids: BTreeSet<String> = k_family.worlds.iter().map(|w| w.world_id.clone()).collect();
    let report = certify_pointwise_fiber(&FiberCertificationRequest {
        family: &k_family,
        observer: &rich_observer,
        observed_record: &obs_pos,
        coverage: &cov,
        depends_on_unverified_assumption: false,
        candidate_injected_fields: &empty_injected,
        candidate_submitted_world_ids: Some(&all_k_ids),
        candidate_extra_worlds: &[],
    })
    .expect("positive control eval");
    assert_eq!(report.verdict, EpistemicVerdictStatus::CertifiedInK);
    assert_eq!(
        report.qualification_level,
        QualificationLevel::L3KScopedCertified
    );
    assert!(report.verdict.is_universal_assertion());
    assert_eq!(
        report.compatible_world_ids,
        vec!["w_independent".to_string()]
    );

    // 2. Open hypothesis admission: L1 allows open hypotheses without full generative model if falsifiable checks exist.
    let open_hyp = ProposalMutation {
        proposal_id: "hyp_alt_motive".to_string(),
        slot: ChangeSlot::DeltaFactHypothesis,
        target_predicates_written: BTreeSet::from(["ex:candidateMotive".to_string()]),
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: false,
        preconditions_met: false,
        resource_deducted: false,
        effective_cursor: 42,
        current_cursor: 42,
        distinguishing_expectations: vec!["reaction differs when accompanied".to_string()],
        competing_explanations: vec!["avoiding_person".to_string(), "avoiding_place".to_string()],
        pending_checks: vec!["check next scene reaction".to_string()],
    };
    assert_eq!(
        admit_open_hypothesis(&open_hyp).expect("open hypothesis L1"),
        QualificationLevel::L1OpenHypothesis
    );

    // 3. Legitimate authorized state transition vs retroactive history rewrite.
    let protected = ProtectedCorePredicates {
        acceptance_predicates: BTreeSet::from(["sys:verdictAccepted".to_string()]),
        ..ProtectedCorePredicates::default()
    };
    let graph = DependencyGraphModel::default();
    let legal_trans = ProposalMutation {
        proposal_id: "dispatch_delivery".to_string(),
        slot: ChangeSlot::DeltaMechTransition,
        target_predicates_written: BTreeSet::from(["ex:packageDelivered".to_string()]),
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: true,
        preconditions_met: true,
        resource_deducted: true,
        effective_cursor: 45,
        current_cursor: 42,
        distinguishing_expectations: Vec::new(),
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    };
    assert!(matches!(
        check_self_licensing_firewall(&legal_trans, &protected, &graph),
        FirewallDecision::Admitted {
            level: QualificationLevel::L2ConditionalWitness,
            ..
        }
    ));

    let mut retro_trans = legal_trans;
    retro_trans.effective_cursor = 10;
    assert!(matches!(
        check_self_licensing_firewall(&retro_trans, &protected, &graph),
        FirewallDecision::Rejected { ref reason_code, .. } if reason_code == "RETROACTIVE_HISTORY_VIOLATION"
    ));
}
