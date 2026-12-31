use rena_plugin_spi::{CallerPrincipalKind, McpProfile, PluginCaller};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::MemoryDataset;
use rena_world_api::spi::{
    ActionArgValue, ActionInvocation, ActionParamSpec, ActionSchema, AnchorSpec, BoundaryKind,
    BoundedStockSpec, CanonizeOptions, ClockSpec, DimensionsSpec, FlowEndpoint, FlowMatch,
    FlowTemplate, GraphEffect, MechanismBundle, PerspectiveSpec, ProposalDecideAction,
    ProposalDecideRequest, ProposalPayload, ProposalStatus, ProposalSubmitRequest,
    ProposalWorkAction, ProposalWorkRequest, SpiError, WorldDelta, XSD_DOUBLE,
};
use rena_world_api::{
    with_active_caller, FocusBudgetLimits, FocusBudgetMode, PatchProbeConfig, WorldEngine,
    WorldStageRequest,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const NS: &str = "urn:test:p23a_hooks:";

fn caller_with(kind: CallerPrincipalKind, profile: McpProfile, obo: Option<&str>) -> PluginCaller {
    PluginCaller {
        tenant: Some("default".into()),
        user: Some(format!("{:?}", kind)),
        authenticated: true,
        principal_kind: kind,
        max_mcp_profile: profile,
        on_behalf_of: obo.map(str::to_string),
        effective_mcp_profile: profile,
        ..Default::default()
    }
}

fn agent_caller() -> PluginCaller {
    caller_with(
        CallerPrincipalKind::AutonomousAgent,
        McpProfile::Agent,
        None,
    )
}

fn author_caller() -> PluginCaller {
    caller_with(CallerPrincipalKind::HumanAuthor, McpProfile::Author, None)
}

fn admin_caller() -> PluginCaller {
    caller_with(CallerPrincipalKind::SystemAdmin, McpProfile::Admin, None)
}

fn proxy_caller(obo: Option<&str>) -> PluginCaller {
    caller_with(
        CallerPrincipalKind::TrustedPlatformProxy,
        McpProfile::Author,
        obo,
    )
}

fn base_turtle() -> Vec<u8> {
    format!(
        "@prefix ex: <{NS}> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
         ex:Hero a ex:Actor ; ex:mana \"50.0\"^^xsd:double .\n"
    )
    .into_bytes()
}

fn bundle_with_orphan() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "p23a-hooks-focus-lease".into(),
        dimensions: DimensionsSpec {
            base: vec!["mana".into(), "day".into()],
            ..Default::default()
        },
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "mana_regen".into(),
            description: "Anchored mana regen".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Actor".into(),
                var: Some("h".into()),
                ..Default::default()
            },
            inflow: Some(FlowEndpoint {
                target: "h".into(),
                stock: "ex:mana".into(),
            }),
            rate_expression: "1.0[mana/day]".into(),
            rate_unit: "mana/day".into(),
            ..Default::default()
        }],
        stock_boundaries: vec![BoundedStockSpec {
            entity_type: "ex:Actor".into(),
            stock: "ex:orphan_gauge".into(),
            min: Some(0.0),
            max: Some(100.0),
            kind: BoundaryKind::DepletionOrSaturation,
        }],
        anchors: vec![AnchorSpec {
            id: "q_mana".into(),
            kind: "question".into(),
            summary: String::new(),
            focus_entities: Vec::new(),
            target_stock: Some("ex:mana".into()),
            activation_condition: None,
            weight: None,
        }],
        ..Default::default()
    }
}

fn orphan_delta(world: &str, branch: &str, subject_local: &str, val: &str) -> WorldDelta {
    WorldDelta {
        world_id: world.to_string(),
        branch_id: branch.to_string(),
        quad_inserts: vec![Quad {
            s: Term::NamedNode(NamedNode::new(format!("{NS}{subject_local}"))),
            p: NamedNode::new(format!("{NS}orphan_gauge")),
            o: Term::Literal(Literal {
                lexical: val.into(),
                datatype: Some(NamedNode::new(XSD_DOUBLE)),
                lang: None,
                dir: None,
            }),
            g: None,
        }],
        ..Default::default()
    }
}

#[test]
fn all_four_write_paths_run_focus_budget_enforce_and_exempt_humans() {
    let ds = Arc::new(MemoryDataset::new(1));
    let engine = WorldEngine::from_dataset(ds).with_focus_budget_mode(FocusBudgetMode::Enforce);
    assert_eq!(engine.focus_budget_mode(), FocusBudgetMode::Enforce);

    let world = "focus_w".to_string();
    let main_b = "main".to_string();
    let h0 = engine
        .init_branch_from_turtle(&world, &main_b, &base_turtle(), Some(bundle_with_orphan()))
        .unwrap();

    // Path 1: promote_evolution_step (mutate path)
    let agent_mut = with_active_caller(Some(agent_caller()), || {
        engine.promote_evolution_step(
            &world,
            &main_b,
            &h0,
            orphan_delta(&world, &main_b, "Hero", "7.0"),
            None,
            &PatchProbeConfig::default(),
            "mut-agent-1",
            None,
        )
    });
    assert!(matches!(agent_mut, Err(SpiError::FocusBudgetExceeded(_))));

    let proxy_no_obo = with_active_caller(Some(proxy_caller(None)), || {
        engine.promote_evolution_step(
            &world,
            &main_b,
            &h0,
            orphan_delta(&world, &main_b, "Hero", "7.0"),
            None,
            &PatchProbeConfig::default(),
            "mut-proxy-no-obo",
            None,
        )
    });
    assert!(matches!(
        proxy_no_obo,
        Err(SpiError::FocusBudgetExceeded(_))
    ));

    let (_, r_author) = with_active_caller(Some(author_caller()), || {
        engine.promote_evolution_step(
            &world,
            &main_b,
            &h0,
            orphan_delta(&world, &main_b, "Hero", "7.0"),
            None,
            &PatchProbeConfig::default(),
            "mut-author-1",
            Some("author".into()),
        )
    })
    .unwrap();
    let (_, r_admin) = with_active_caller(Some(admin_caller()), || {
        engine.promote_evolution_step(
            &world,
            &main_b,
            &r_author.new_head,
            orphan_delta(&world, &main_b, "NpcA", "8.0"),
            None,
            &PatchProbeConfig::default(),
            "mut-admin-1",
            Some("admin".into()),
        )
    })
    .unwrap();
    let (_, r_proxy_ok) = with_active_caller(Some(proxy_caller(Some("human-op"))), || {
        engine.promote_evolution_step(
            &world,
            &main_b,
            &r_admin.new_head,
            orphan_delta(&world, &main_b, "NpcB", "9.0"),
            None,
            &PatchProbeConfig::default(),
            "mut-proxy-ok",
            Some("proxy".into()),
        )
    })
    .unwrap();
    let _ = r_proxy_ok.new_head;

    // Path 2: world_stage (both partial_admit=false and partial_admit=true)
    for partial in [false, true] {
        let stage_req = WorldStageRequest {
            perspective: PerspectiveSpec::Omniscient,
            turtle: Some(format!(
                "@prefix ex: <{NS}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\nex:Hero ex:orphan_gauge \"11.0\"^^xsd:double .\n"
            )),
            partial_admit: partial,
            ..Default::default()
        };
        let err = with_active_caller(Some(agent_caller()), || {
            engine.world_stage(&world, &main_b, &stage_req, None)
        })
        .unwrap_err();
        assert_eq!(err.status, 422);
        assert!(matches!(err.error, SpiError::FocusBudgetExceeded(_)));
    }
    let (stage_ok, _) = with_active_caller(Some(author_caller()), || {
        engine.world_stage(
            &world,
            &main_b,
            &WorldStageRequest {
                perspective: PerspectiveSpec::Omniscient,
                turtle: Some(format!(
                    "@prefix ex: <{NS}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\nex:HeroStage ex:orphan_gauge \"12.0\"^^xsd:double .\n"
                )),
                ..Default::default()
            },
            None,
        )
    })
    .unwrap();
    assert!(stage_ok.admitted);
    let head_now = stage_ok.head;

    // Path 3: canonize_branch
    let feat = "feat_orphan".to_string();
    let fh0 = engine.fork_branch(&world, &main_b, &feat).unwrap();
    let _ = with_active_caller(Some(author_caller()), || {
        engine.promote_evolution_step(
            &world,
            &feat,
            &fh0,
            orphan_delta(&world, &feat, "HeroFeat", "13.0"),
            None,
            &PatchProbeConfig::default(),
            "feat-mut",
            Some("author".into()),
        )
    })
    .unwrap();

    let canon_agent = with_active_caller(Some(agent_caller()), || {
        engine.canonize_branch(
            &world,
            &feat,
            &main_b,
            &CanonizeOptions {
                operation_id: "canon-agent".into(),
                actor: None,
                anchored_at: Some("2026-12-04T15:00:00Z".into()),
                allow_commutative_fast_rebase: true,
                ..CanonizeOptions::default()
            },
            None,
        )
    });
    assert!(matches!(canon_agent, Err(SpiError::FocusBudgetExceeded(_))));

    let canon_author = with_active_caller(Some(author_caller()), || {
        engine.canonize_branch(
            &world,
            &feat,
            &main_b,
            &CanonizeOptions {
                operation_id: "canon-author".into(),
                actor: Some("author".into()),
                anchored_at: Some("2026-12-04T15:00:05Z".into()),
                allow_commutative_fast_rebase: true,
                ..CanonizeOptions::default()
            },
            None,
        )
    })
    .unwrap();
    assert_ne!(canon_author.new_head, head_now);

    // Path 4: commit_proposal
    engine
        .submit_proposal(
            &world,
            &main_b,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-orphan".into()),
                payload: ProposalPayload::StageTurtle {
                    perspective: PerspectiveSpec::Omniscient,
                    turtle: Some(format!(
                        "@prefix ex: <{NS}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\nex:HeroProp ex:orphan_gauge \"14.0\"^^xsd:double .\n"
                    )),
                    revealed_claims: Vec::new(),
                    aliases: Default::default(),
                    partial_admit: false,
                    extra_roots: Vec::new(),
                },
                idempotency_key: None,
                ttl_seconds: None,
                anchored_at: Some("2026-12-04T15:01:00Z".into()),
                created_by: Some("author".into()),
            },
        )
        .unwrap();
    engine
        .work_proposal(
            &world,
            &main_b,
            "prop-orphan",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Verify,
                anchored_at: Some("2026-12-04T15:01:10Z".into()),
                actor: None,
            },
        )
        .unwrap();
    engine
        .decide_proposal(
            &world,
            &main_b,
            "prop-orphan",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-04T15:01:20Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("ok".into()),
                idempotency_key: None,
            },
        )
        .unwrap();

    let commit_agent = with_active_caller(Some(agent_caller()), || {
        engine.decide_proposal(
            &world,
            &main_b,
            "prop-orphan",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-04T15:01:30Z".into()),
                decided_by: Some("agent".into()),
                reason: None,
                idempotency_key: None,
            },
        )
    });
    assert!(matches!(
        commit_agent,
        Err(SpiError::FocusBudgetExceeded(_))
    ));

    let commit_author = with_active_caller(Some(author_caller()), || {
        engine.decide_proposal(
            &world,
            &main_b,
            "prop-orphan",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-04T15:01:40Z".into()),
                decided_by: Some("author".into()),
                reason: None,
                idempotency_key: None,
            },
        )
    })
    .unwrap();
    assert_eq!(commit_author.status, ProposalStatus::Committed);
}

#[test]
fn spotlight_lease_grants_temporary_orphan_write_and_expires_without_deleting_canonical_triples() {
    let ds = Arc::new(MemoryDataset::new(1));
    let engine = WorldEngine::from_dataset(ds).with_focus_budget_mode(FocusBudgetMode::Enforce);
    let world = "lease_w".to_string();
    let branch = "main".to_string();
    let h0 = engine
        .init_branch_from_turtle(&world, &branch, &base_turtle(), Some(bundle_with_orphan()))
        .unwrap();

    // Without lease: agent cannot write `orphan_gauge`.
    let denied = with_active_caller(Some(agent_caller()), || {
        engine.promote_evolution_step(
            &world,
            &branch,
            &h0,
            orphan_delta(&world, &branch, "Hero", "1.0"),
            None,
            &PatchProbeConfig::default(),
            "no-lease",
            None,
        )
    });
    assert!(matches!(denied, Err(SpiError::FocusBudgetExceeded(_))));

    // Grant TTL=2 lease for `orphan_gauge` -> agent succeeds at epochs 0 & 1.
    let lease = engine.grant_spotlight_lease(
        &branch,
        BTreeSet::from(["orphan_gauge".to_string()]),
        "agent-worker",
        2,
    );
    assert_eq!(lease.expires_at_step, 2);

    let (_, r1) = with_active_caller(Some(agent_caller()), || {
        engine.promote_evolution_step(
            &world,
            &branch,
            &h0,
            orphan_delta(&world, &branch, "Hero", "2.0"),
            None,
            &PatchProbeConfig::default(),
            "lease-write-1",
            None,
        )
    })
    .unwrap();

    assert_eq!(engine.advance_spotlight_epoch(&branch), 1);
    let (_, r2) = with_active_caller(Some(agent_caller()), || {
        engine.promote_evolution_step(
            &world,
            &branch,
            &r1.new_head,
            orphan_delta(&world, &branch, "Hero2", "3.0"),
            None,
            &PatchProbeConfig::default(),
            "lease-write-2",
            None,
        )
    })
    .unwrap();

    // Advance to epoch 2 -> lease expires, next agent write fails 422, canonical triples remain intact!
    assert_eq!(engine.advance_spotlight_epoch(&branch), 2);
    assert!(engine
        .spotlight_leases()
        .active_leased_stocks(&branch)
        .is_empty());

    let expired_err = with_active_caller(Some(agent_caller()), || {
        engine.promote_evolution_step(
            &world,
            &branch,
            &r2.new_head,
            orphan_delta(&world, &branch, "Hero3", "4.0"),
            None,
            &PatchProbeConfig::default(),
            "lease-expired",
            None,
        )
    });
    assert!(matches!(expired_err, Err(SpiError::FocusBudgetExceeded(_))));

    let snap = engine.snapshot(&world, &branch).unwrap();
    let has_hero = snap.state_quads().iter().any(|q| {
        matches!(&q.s, Term::NamedNode(s) if s.0 == format!("{NS}Hero"))
            && q.p.0 == format!("{NS}orphan_gauge")
    });
    assert!(
        has_hero,
        "expired lease must never destroy canonical triples"
    );

    // Verify max_branch_triples limit triggers 422 for agent and exempts HumanAuthor.
    engine.set_focus_budget_limits(FocusBudgetLimits {
        max_branch_triples: 2,
        max_orphan_writes: 100,
    });
    let cap_agent = with_active_caller(Some(agent_caller()), || {
        engine.promote_evolution_step(
            &world,
            &branch,
            &r2.new_head,
            orphan_delta(&world, &branch, "HeroCap", "5.0"),
            None,
            &PatchProbeConfig::default(),
            "cap-agent",
            None,
        )
    });
    assert!(matches!(cap_agent, Err(SpiError::FocusBudgetExceeded(_))));

    with_active_caller(Some(author_caller()), || {
        engine.promote_evolution_step(
            &world,
            &branch,
            &r2.new_head,
            orphan_delta(&world, &branch, "HeroCap", "5.0"),
            None,
            &PatchProbeConfig::default(),
            "cap-author",
            Some("author".into()),
        )
    })
    .unwrap();
}

#[test]
fn t07_t08_focus_budget_enforce_rejects_jumpstock_and_setscalar_orphan_writes() {
    let ds = Arc::new(MemoryDataset::new(1));
    let engine = WorldEngine::from_dataset(ds).with_focus_budget_mode(FocusBudgetMode::Enforce);

    let dual_jump = ActionSchema {
        id: "DualJump".into(),
        parameters: vec![ActionParamSpec::new("actor", "ex:Actor")],
        preconditions: vec!["actor.mana >= 5.0".into()],
        effects: vec![
            GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "ex:mana".into(),
                delta: Some(-5.0),
                delta_param: None,
                delta_factor: None,
            },
            GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "ex:orphan_gauge".into(),
                delta: Some(3.0),
                delta_param: None,
                delta_factor: None,
            },
        ],
        ..Default::default()
    };
    let set_orphan_scalar = ActionSchema {
        id: "SetOrphanScalar".into(),
        parameters: vec![ActionParamSpec::new("actor", "ex:Actor")],
        effects: vec![GraphEffect::SetScalar {
            target: "actor".into(),
            stock: "ex:orphan_scalar".into(),
            value: 77.0,
        }],
        ..Default::default()
    };
    let read_discrete = ActionSchema {
        id: "ReadDiscrete".into(),
        parameters: vec![ActionParamSpec::new("actor", "ex:Actor")],
        preconditions: vec!["actor.orphan_gauge >= 0.0 && actor.orphan_scalar >= 0.0".into()],
        ..Default::default()
    };

    let mut bundle = bundle_with_orphan();
    bundle.stock_boundaries.clear();
    bundle.action_schemas = vec![dual_jump, set_orphan_scalar, read_discrete];

    let ttl = format!(
        "@prefix ex: <{NS}> .\n\
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
         ex:Hero a ex:Actor ;\n\
             ex:mana \"50.0\"^^xsd:double ;\n\
             ex:orphan_gauge \"10.0\"^^xsd:double ;\n\
             ex:orphan_scalar \"1.0\"^^xsd:double .\n"
    )
    .into_bytes();

    let world = "focus_t07_t08".to_string();
    let branch = "main".to_string();
    engine
        .init_branch_from_turtle(&world, &branch, &ttl, Some(bundle.clone()))
        .unwrap();

    let inv = |schema_id: &str| ActionInvocation {
        schema_id: schema_id.to_string(),
        actor: format!("{NS}Hero"),
        args: BTreeMap::from([("actor".into(), ActionArgValue::Symbol(format!("{NS}Hero")))]),
    };

    // AutonomousAgent must be blocked with FocusBudgetExceeded for BOTH DualJump (JumpStock) and SetOrphanScalar (SetScalar).
    for (schema_id, op_id) in [
        ("DualJump", "agent-dual-jump"),
        ("SetOrphanScalar", "agent-set-scalar"),
    ] {
        let err = with_active_caller(Some(agent_caller()), || {
            engine.step_action_with_cursor(
                &world,
                &branch,
                &inv(schema_id),
                &bundle.action_schemas,
                op_id,
                None,
            )
        })
        .unwrap_err();
        assert!(
            matches!(err, SpiError::FocusBudgetExceeded(_)),
            "{schema_id} must trigger FocusBudgetExceeded for AutonomousAgent, got {err:?}"
        );
    }

    // World stage directly targeting discrete-only `orphan_scalar` must also fail 422 FOCUS_BUDGET_EXCEEDED for Agent.
    let stage_err = with_active_caller(Some(agent_caller()), || {
        engine.world_stage(
            &world,
            &branch,
            &WorldStageRequest {
                perspective: PerspectiveSpec::Omniscient,
                turtle: Some(format!(
                    "@prefix ex: <{NS}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\nex:Hero ex:orphan_scalar \"99.0\"^^xsd:double .\n"
                )),
                ..Default::default()
            },
            None,
        )
    })
    .unwrap_err();
    assert_eq!(stage_err.status, 422);
    assert!(matches!(stage_err.error, SpiError::FocusBudgetExceeded(_)));

    // HumanAuthor remains exempt and executes both schemas cleanly.
    with_active_caller(Some(author_caller()), || {
        engine.step_action_with_cursor(
            &world,
            &branch,
            &inv("DualJump"),
            &bundle.action_schemas,
            "author-dual-jump",
            None,
        )
    })
    .unwrap();
    with_active_caller(Some(author_caller()), || {
        engine.step_action_with_cursor(
            &world,
            &branch,
            &inv("SetOrphanScalar"),
            &bundle.action_schemas,
            "author-set-scalar",
            None,
        )
    })
    .unwrap();
}
