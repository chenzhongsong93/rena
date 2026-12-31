#[allow(dead_code)]
#[path = "../../rena-world-planner/tests/common/archive.rs"]
mod archive;
use archive::{
    archive_turn_spec, archive_variants_v1, build_archive_mechanisms, build_archive_turtle,
};
use rena_rdf::term::Term;
use rena_world_api::spi::{
    events_graph_iri, state_graph_iri, ActionArgValue, ActionInvocation, FlowEndpoint, FlowMatch,
    FlowTemplate, GoalSpec, IntegrationBudget, InvariantCheck, MechanismBundle, MechanismPatch,
    PlanSearchResult, SearchBudget, SpiError, Truth4,
};
use rena_world_api::{
    audit_permutation_invariance, canonical_action_signature, PatchProbeConfig, RequestPrincipal,
    RuleBaselinePolicy, TenantSourceAclHook, TurnSearchOutcome, UtilityLookaheadPolicy,
    WorldEngine,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

fn guandu_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("world-benchmarks-v1")
        .join("guandu-supply-v1")
}

fn load_guandu_bundle() -> (Vec<u8>, MechanismBundle) {
    let dir = guandu_fixture_dir();
    let ttl = std::fs::read(dir.join("world.ttl")).unwrap();
    let raw = std::fs::read_to_string(dir.join("mechanisms.json")).unwrap();
    let bundle: MechanismBundle = serde_json::from_str(&raw).unwrap();
    (ttl, bundle)
}

fn term_as_f64(t: &Term) -> f64 {
    match t {
        Term::Literal(l) => l.lexical.parse::<f64>().unwrap(),
        other => panic!("expected numeric literal, got {other:?}"),
    }
}

#[test]
fn m2_anchor2_archive_variants_e2e_and_rdf_sparql_readback() {
    let engine = WorldEngine::open_rdf_memory();
    let budget = SearchBudget {
        max_depth: 8,
        beam_width: 70,
        max_expansions: 50_000,
    };

    let mut feasible_ids = Vec::new();
    let mut v05_witness = None;

    for v in archive_variants_v1() {
        let ttl = build_archive_turtle(&v);
        let bundle = build_archive_mechanisms(&v);
        let world_id = format!("w-{}", v.id);
        let branch_id = "main".to_string();
        let h0 = engine
            .init_branch_from_turtle(&world_id, &branch_id, &ttl, Some(bundle))
            .unwrap();
        let spec = archive_turn_spec(&v);
        let outcome = engine
            .search_multi_actor_turns(&world_id, &branch_id, &spec, &budget)
            .unwrap();

        // Planning must not mutate authoritative head.
        assert_eq!(
            engine
                .snapshot(&world_id, &branch_id)
                .unwrap()
                .head_digest(),
            &h0
        );

        match outcome {
            TurnSearchOutcome::Feasible(witnesses) => {
                assert!(!witnesses.is_empty());
                let best = &witnesses[0];
                let scalars = engine
                    .verify_turn_witness(&world_id, &branch_id, &spec, best)
                    .unwrap();
                let delivered = scalars.get("ar:manifest.delivered").copied().unwrap_or(0.0);
                assert!(delivered >= 1.0 - 1e-9, "{} delivered={delivered}", v.id);
                feasible_ids.push(v.id.clone());
                if v.id == "V05" {
                    v05_witness = Some((v, spec, best.clone()));
                }
            }
            TurnSearchOutcome::Unreachable(core) | TurnSearchOutcome::BudgetExhausted(core) => {
                if v.id == "V07" {
                    assert!(
                        !core.blocked_rules.is_empty()
                            && core
                                .blocked_rules
                                .iter()
                                .any(|r| r.contains("archive_certify")
                                    || r.contains("archive_deliver")),
                        "V07 must identify unsatisfied schema precondition bottleneck: {core:?}"
                    );
                }
            }
        }
    }

    assert_eq!(feasible_ids, vec!["V02", "V03", "V04", "V05", "V06"]);

    // Replay winning V05 witness step-by-step via WorldEngine onto authoritative RDF graphs + SPARQL readback.
    let (v05, v05_spec, best_v05) = v05_witness.expect("V05 witness missing");
    let v05_bundle = build_archive_mechanisms(&v05);
    let w5 = "w-V05".to_string();
    let b5 = "main".to_string();
    let step_budget = IntegrationBudget {
        dt: v05_bundle.clock.integration_dt.max(0.05),
        ..IntegrationBudget::default()
    };

    for (turn_idx, row) in best_v05.steps.iter().enumerate() {
        for (actor_iri, label) in row {
            let opt = v05_spec
                .actors
                .iter()
                .find(|a| &a.actor_iri == actor_iri)
                .and_then(|a| a.options.iter().find(|o| &o.label == label))
                .expect("witness option missing");
            let inv = ActionInvocation {
                schema_id: opt.schema_id.clone(),
                actor: actor_iri.clone(),
                args: opt.args.clone(),
            };
            engine
                .step_action(
                    &w5,
                    &b5,
                    &inv,
                    &v05_bundle.action_schemas,
                    format!("v05-t{turn_idx}-{actor_iri}"),
                )
                .unwrap();
        }
        engine
            .advance_time(
                &w5,
                &b5,
                v05_spec.step_duration,
                &step_budget,
                format!("v05-adv-{turn_idx}"),
            )
            .unwrap();
    }

    let state_g = state_graph_iri(&w5, &b5);
    let events_g = events_graph_iri(&w5, &b5);
    let q_state = format!(
        "PREFIX ar: <urn:rena:benchmark:archive:V05:>
         SELECT ?delivered WHERE {{ GRAPH <{state_g}> {{ ar:manifest ar:delivered ?delivered . }} }}"
    );
    let rows = engine.query_sparql(&q_state).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(term_as_f64(&rows[0]["delivered"]) >= 1.0 - 1e-9);

    let q_events = format!(
        "SELECT ?kind WHERE {{ GRAPH <{events_g}> {{ ?ev a <urn:rena:world-vocab:CommittedEvent> ; <urn:rena:world-vocab:eventKind> ?kind . }} }}"
    );
    let ev_rows = engine.query_sparql(&q_events).unwrap();
    assert!(
        !ev_rows.is_empty(),
        "expected committed events in RDF graph"
    );

    // Audit UtilityLookaheadPolicy 100% permutation invariance on grounded V05 candidate offers.
    let mut g5_engine = WorldEngine::open_rdf_memory();
    let v05_ttl = build_archive_turtle(&v05);
    let _ = g5_engine
        .init_branch_from_turtle("w-perm", "main", &v05_ttl, Some(v05_bundle.clone()))
        .unwrap();
    // Advance until process/seal options or audit direct grounded actions on Qiao.
    let qiao_id = "ar:qiao".to_string();
    let qiao_view = g5_engine
        .project_actor_view(&"w-perm".into(), &"main".into(), &qiao_id)
        .unwrap();
    let offered = g5_engine
        .ground_actions_for(
            &"w-perm".into(),
            &"main".into(),
            &qiao_id,
            &v05_bundle.action_schemas,
        )
        .unwrap();
    assert!(offered.len() >= 2);
    let trimmed: Vec<_> = offered.into_iter().take(3).collect();
    if trimmed.len() == 3 {
        let previews = g5_engine
            .preview_actions_for(
                &"w-perm".into(),
                &"main".into(),
                &qiao_id,
                &trimmed,
                v05_spec.step_duration,
                &step_budget,
            )
            .unwrap();
        let mut policy = UtilityLookaheadPolicy::default();
        policy
            .stock_delta_weights
            .insert("ar:queue.ar:backlog".into(), -5.0);
        policy
            .stock_delta_weights
            .insert("ar:whispers.ar:alarm".into(), -3.0);
        let perms = vec![
            vec![0, 1, 2],
            vec![0, 2, 1],
            vec![1, 0, 2],
            vec![1, 2, 0],
            vec![2, 0, 1],
            vec![2, 1, 0],
        ];
        let (sig, count) =
            audit_permutation_invariance(&policy, &qiao_view, &trimmed, &previews, &perms).unwrap();
        assert_eq!(count, 6);
        assert!(!sig.is_empty());
    }
    // Keep clippy clean if g5_engine was not mutated further.
    g5_engine = g5_engine.with_hook(Arc::new(TenantSourceAclHook::from_secret_key([7u8; 32])));
    let _ = g5_engine
        .snapshot(&"w-perm".into(), &"main".into())
        .unwrap();
}

#[test]
fn m2_anchor1_guandu_patch_validation_arms_and_tenant_acl_e2e() {
    let (ttl, bundle) = load_guandu_bundle();
    let disk_dir =
        std::env::temp_dir().join(format!("rena-world-api-m2-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&disk_dir);
    let engine = WorldEngine::open_rdf_disk(&disk_dir).unwrap();
    let w = "guandu".to_string();
    let main_b = "main".to_string();
    engine
        .init_branch_from_turtle(&w, &main_b, &ttl, Some(bundle.clone()))
        .unwrap();

    // 1. S2 counterfactual bifurcation + witness search via WorldEngine (Arm D).
    let s2_b = "s2".to_string();
    engine.fork_branch(&w, &main_b, &s2_b).unwrap();
    engine
        .overwrite_double_property(&w, &s2_b, "gd:WuchaoDepot", "gd:garrison", 30_000.0)
        .unwrap();
    engine
        .overwrite_double_property(&w, &s2_b, "gd:WuchaoDepot", "gd:alertness", 60.0)
        .unwrap();
    let h_s2 = engine
        .overwrite_double_property(&w, &s2_b, "gd:YuanYangwuCamp", "gd:troops", 80_000.0)
        .unwrap();

    let tips = engine
        .probe_bifurcations(
            &w,
            &s2_b,
            20.0,
            &SearchBudget {
                max_depth: 2,
                beam_width: 8,
                max_expansions: 16,
            },
        )
        .unwrap();
    assert!(tips
        .iter()
        .any(|t| t.intervention_summary.contains("BlockRoute")));

    let s2_plan = engine
        .search_witnesses(
            &w,
            &s2_b,
            &GoalSpec {
                target_expression: "gd:YuanYangwuCamp.moraleState == gd:Panicking".into(),
                horizon: 16.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 6,
                beam_width: 24,
                max_expansions: 256,
            },
        )
        .unwrap();
    assert!(matches!(s2_plan, PlanSearchResult::FeasibleWitnesses(_)));
    assert_eq!(engine.snapshot(&w, &s2_b).unwrap().head_digest(), &h_s2);

    // 2. Offline Policy Arms comparison: Arm A disabled (0 calls), Arm B baseline vs Arm C lookahead.
    let cao_faction = "gd:CaoFaction".to_string();
    let cao_view = engine.project_actor_view(&w, &s2_b, &cao_faction).unwrap();
    let offers = engine
        .ground_actions_for(&w, &s2_b, &cao_faction, &bundle.action_schemas)
        .unwrap();
    assert!(!offers.is_empty());

    let arm_c_budget = IntegrationBudget {
        dt: bundle.clock.integration_dt,
        ..IntegrationBudget::default()
    };
    let previews = engine
        .preview_actions_for(&w, &s2_b, &cao_faction, &offers, 2.0, &arm_c_budget)
        .unwrap();

    let arm_b = RuleBaselinePolicy {
        preferred_schemas: vec!["ReinforceGarrison".into(), "DeliverIntel".into()],
    };
    let mut arm_c = UtilityLookaheadPolicy::default();
    arm_c
        .stock_delta_weights
        .insert("gd:YuanYangwuCamp.gd:grainStock".into(), -1.0);
    let dec_b = engine
        .select_policy(&arm_b, &cao_view, &offers, &previews)
        .unwrap();
    let dec_c = engine
        .select_policy(&arm_c, &cao_view, &offers, &previews)
        .unwrap();
    assert_eq!(offers[dec_c.chosen_index].schema_id, "BlockRoute");
    assert!(!canonical_action_signature(&offers[dec_b.chosen_index])
        .unwrap()
        .is_empty());

    // 3. Tier-2 MechanismPatch 3-stage validation on post-raid S1 branch.
    let patch_b = "s1_patch".to_string();
    engine.fork_branch(&w, &main_b, &patch_b).unwrap();
    engine
        .advance_time(&w, &patch_b, 1.0, &arm_c_budget, "patch-d0-1")
        .unwrap();
    engine
        .step_action(
            &w,
            &patch_b,
            &ActionInvocation {
                schema_id: "DeliverIntel".into(),
                actor: "gd:XuYou".into(),
                args: BTreeMap::from([
                    ("sender".into(), ActionArgValue::Symbol("gd:XuYou".into())),
                    (
                        "recipient".into(),
                        ActionArgValue::Symbol("gd:CaoCao".into()),
                    ),
                    (
                        "claim".into(),
                        ActionArgValue::Symbol("gd:Claim_WuchaoWeaklyGuarded".into()),
                    ),
                    ("asserted_truth".into(), ActionArgValue::Truth(Truth4::True)),
                ]),
            },
            &bundle.action_schemas,
            "patch-intel",
        )
        .unwrap();
    engine
        .advance_time(&w, &patch_b, 1.0, &arm_c_budget, "patch-d1-2")
        .unwrap();
    engine
        .step_action(
            &w,
            &patch_b,
            &ActionInvocation {
                schema_id: "RaidDepot".into(),
                actor: "gd:CaoFaction".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("gd:CaoFaction".into()),
                    ),
                    (
                        "depot".into(),
                        ActionArgValue::Symbol("gd:WuchaoDepot".into()),
                    ),
                    ("strike_force".into(), ActionArgValue::Number(5000.0)),
                ]),
            },
            &bundle.action_schemas,
            "patch-raid",
        )
        .unwrap();

    let h_pre_patch = engine.snapshot(&w, &patch_b).unwrap().head_digest().clone();
    let probe_cfg = PatchProbeConfig {
        probe_horizon: 5.0,
        standard_dt: 0.1,
        stress_dt: 0.5,
        max_substeps: 10_000,
        max_magnitude: 1e12,
        invariants: vec![InvariantCheck {
            id: "camp_grain_floor".into(),
            entity_type: "gd:MilitaryCamp".into(),
            condition: "self.grainStock >= 12000.0".into(),
        }],
    };

    // (a) Unit mismatch rejected cleanly without mutating authoritative branch.
    let bad_unit_patch = MechanismPatch {
        patch_id: "bad-unit".into(),
        added_flows: vec![FlowTemplate {
            id: "BadUnitRation".into(),
            description: "wrong unit".into(),
            match_spec: FlowMatch {
                entity_type: "gd:MilitaryCamp".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "camp.troops * 0.008[soldier/(soldier*day)]".into(),
            rate_unit: "grain_dan/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "camp".into(),
                stock: "gd:grainStock".into(),
            }),
            ..FlowTemplate::default()
        }],
        ..MechanismPatch::default()
    };
    assert!(
        !engine
            .validate_patch(&w, &patch_b, &bad_unit_patch, &probe_cfg)
            .unwrap()
            .accepted
    );
    assert!(matches!(
        engine.promote_patch(&w, &patch_b, &bad_unit_patch, &probe_cfg, "bad-u", None),
        Err(SpiError::AdmissionDenied(_))
    ));
    assert_eq!(
        engine.snapshot(&w, &patch_b).unwrap().head_digest(),
        &h_pre_patch
    );

    // (b) Division-by-zero instability rejected in Stage 2.
    let div_zero_patch = MechanismPatch {
        patch_id: "div-zero".into(),
        added_flows: vec![FlowTemplate {
            id: "DivZeroInstability".into(),
            description: "zero divisor".into(),
            match_spec: FlowMatch {
                entity_type: "gd:MilitaryCamp".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "(camp.grainStock / (camp.troops - camp.troops)) * 1.0[soldier/day]"
                .into(),
            rate_unit: "grain_dan/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "camp".into(),
                stock: "gd:grainStock".into(),
            }),
            ..FlowTemplate::default()
        }],
        ..MechanismPatch::default()
    };
    let div_zero_rep = engine
        .validate_patch(&w, &patch_b, &div_zero_patch, &probe_cfg)
        .unwrap();
    assert!(!div_zero_rep.accepted);
    assert_eq!(
        engine.snapshot(&w, &patch_b).unwrap().head_digest(),
        &h_pre_patch
    );

    // (c) Invariant regression rejected in Stage 3.
    let bad_inv_patch = MechanismPatch {
        patch_id: "bad-invariant".into(),
        added_flows: vec![FlowTemplate {
            id: "OverDrain".into(),
            description: "breaks grain floor invariant".into(),
            match_spec: FlowMatch {
                entity_type: "gd:MilitaryCamp".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "camp.troops * 0.05[grain_dan/(soldier*day)]".into(),
            rate_unit: "grain_dan/day".into(),
            outflow: Some(FlowEndpoint {
                target: "camp".into(),
                stock: "gd:grainStock".into(),
            }),
            inflow: None,
            ..FlowTemplate::default()
        }],
        ..MechanismPatch::default()
    };
    let bad_inv_rep = engine
        .validate_patch(&w, &patch_b, &bad_inv_patch, &probe_cfg)
        .unwrap();
    assert!(!bad_inv_rep.accepted);
    assert!(bad_inv_rep
        .diagnostics
        .iter()
        .any(|d| d.contains("camp_grain_floor")));
    assert_eq!(
        engine.snapshot(&w, &patch_b).unwrap().head_digest(),
        &h_pre_patch
    );

    // (d) Valid EmergencyGrainRation passes 3-stage check, promotes, and delays FaminePanic beyond day 9.
    let valid_patch = MechanismPatch {
        patch_id: "emergency-ration".into(),
        added_flows: vec![FlowTemplate {
            id: "EmergencyGrainRation".into(),
            description: "Field foraging ration supply".into(),
            match_spec: FlowMatch {
                entity_type: "gd:MilitaryCamp".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "camp.troops * 0.008[grain_dan/(soldier*day)]".into(),
            rate_unit: "grain_dan/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "camp".into(),
                stock: "gd:grainStock".into(),
            }),
            ..FlowTemplate::default()
        }],
        ..MechanismPatch::default()
    };
    let (promo_rep, promo_receipt) = engine
        .promote_patch(
            &w,
            &patch_b,
            &valid_patch,
            &probe_cfg,
            "promote-ration",
            Some("gd:YuanShao".into()),
        )
        .unwrap();
    assert!(promo_rep.accepted);
    assert_ne!(promo_receipt.new_head, h_pre_patch);
    let diff = promo_rep.trajectory_diff.unwrap();
    assert!(
        diff.patched_final["gd:YuanYangwuCamp.grainStock"]
            > diff.baseline_final["gd:YuanYangwuCamp.grainStock"]
    );

    let adv_after_patch = engine
        .advance_time(&w, &patch_b, 7.0, &arm_c_budget, "patch-d2-9")
        .unwrap();
    assert!(
        !adv_after_patch
            .triggered
            .iter()
            .any(|e| e.emit_event.contains("FaminePanic")),
        "EmergencyGrainRation must delay FaminePanic past day 9: {:?}",
        adv_after_patch.triggered
    );

    // 4. Distilled Asset #4 TenantSourceAclHook E2E on WorldEngine.
    let acl_hook = Arc::new(TenantSourceAclHook::new_random().unwrap());
    let acl_engine = WorldEngine::open_memory().with_hook(acl_hook.clone());
    let w_acl = "w-acl".to_string();
    let b_acl = "main".to_string();
    let h_acl0 = acl_engine
        .init_branch_from_turtle(&w_acl, &b_acl, &ttl, Some(bundle.clone()))
        .unwrap();

    let binding = acl_hook.issue_binding("tenant-alpha", "gd:XuYou").unwrap();
    let grant = acl_hook
        .issue_grant(
            "grant-1",
            "tenant-alpha",
            "w-acl",
            "main",
            "urn:rena:world:w-acl:branch:main:",
        )
        .unwrap();
    acl_hook
        .set_principal(
            Some("gd:XuYou".into()),
            RequestPrincipal {
                tenant_id: "tenant-alpha".into(),
                binding: binding.clone(),
                grant: grant.clone(),
            },
        )
        .unwrap();

    let intel_inv = ActionInvocation {
        schema_id: "DeliverIntel".into(),
        actor: "gd:XuYou".into(),
        args: BTreeMap::from([
            ("sender".into(), ActionArgValue::Symbol("gd:XuYou".into())),
            (
                "recipient".into(),
                ActionArgValue::Symbol("gd:CaoCao".into()),
            ),
            (
                "claim".into(),
                ActionArgValue::Symbol("gd:Claim_WuchaoWeaklyGuarded".into()),
            ),
            ("asserted_truth".into(), ActionArgValue::Truth(Truth4::True)),
        ]),
    };
    let ok_rec = acl_engine
        .step_action(&w_acl, &b_acl, &intel_inv, &bundle.action_schemas, "acl-ok")
        .unwrap();
    assert_ne!(ok_rec.new_head, h_acl0);
    let h_acl1 = ok_rec.new_head;

    // Tampered HMAC must be rejected before commit.
    let mut bad_binding = binding.clone();
    bad_binding.hmac_hex = "f".repeat(64);
    acl_hook
        .set_principal(
            Some("gd:XuYou".into()),
            RequestPrincipal {
                tenant_id: "tenant-alpha".into(),
                binding: bad_binding,
                grant: grant.clone(),
            },
        )
        .unwrap();
    let err_hmac = acl_engine
        .step_action(
            &w_acl,
            &b_acl,
            &intel_inv,
            &bundle.action_schemas,
            "acl-bad-hmac",
        )
        .unwrap_err();
    assert!(matches!(err_hmac, SpiError::AdmissionDenied(_)));
    assert_eq!(
        acl_engine.snapshot(&w_acl, &b_acl).unwrap().head_digest(),
        &h_acl1
    );

    // Narrow graph prefix denying :state writes must fail in after_step cleanly.
    let cao_binding = acl_hook
        .issue_binding("tenant-alpha", "gd:CaoFaction")
        .unwrap();
    let cog_only_grant = acl_hook
        .issue_grant(
            "grant-cog-only",
            "tenant-alpha",
            "w-acl",
            "main",
            "urn:rena:world:w-acl:branch:main:cognition:",
        )
        .unwrap();
    acl_hook
        .set_principal(
            Some("gd:CaoFaction".into()),
            RequestPrincipal {
                tenant_id: "tenant-alpha".into(),
                binding: cao_binding,
                grant: cog_only_grant,
            },
        )
        .unwrap();
    let block_inv = ActionInvocation {
        schema_id: "BlockRoute".into(),
        actor: "gd:CaoFaction".into(),
        args: BTreeMap::from([
            (
                "actor".into(),
                ActionArgValue::Symbol("gd:CaoFaction".into()),
            ),
            (
                "route".into(),
                ActionArgValue::Symbol("gd:Route_WuchaoToYangwu".into()),
            ),
            ("interdiction_force".into(), ActionArgValue::Number(5000.0)),
        ]),
    };
    let err_graph = acl_engine
        .step_action(
            &w_acl,
            &b_acl,
            &block_inv,
            &bundle.action_schemas,
            "acl-bad-graph",
        )
        .unwrap_err();
    assert!(err_graph.to_string().contains("graph write denied"));
    assert_eq!(
        acl_engine.snapshot(&w_acl, &b_acl).unwrap().head_digest(),
        &h_acl1
    );

    // Revoking grant-1 blocks execution AND prevents resurrection.
    acl_hook
        .set_principal(
            Some("gd:XuYou".into()),
            RequestPrincipal {
                tenant_id: "tenant-alpha".into(),
                binding,
                grant,
            },
        )
        .unwrap();
    assert!(acl_hook.revoke_grant("grant-1").unwrap());
    let err_revoked = acl_engine
        .step_action(
            &w_acl,
            &b_acl,
            &intel_inv,
            &bundle.action_schemas,
            "acl-revoked",
        )
        .unwrap_err();
    assert!(err_revoked.to_string().contains("revoked"));
    assert_eq!(
        acl_engine.snapshot(&w_acl, &b_acl).unwrap().head_digest(),
        &h_acl1
    );

    let err_resurrect = acl_hook
        .issue_grant(
            "grant-1",
            "tenant-alpha",
            "w-acl",
            "main",
            "urn:rena:world:w-acl:branch:main:",
        )
        .unwrap_err();
    assert!(err_resurrect.to_string().contains("resurrection forbidden"));

    drop(engine);
    let _ = std::fs::remove_dir_all(&disk_dir);
}
