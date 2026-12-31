use rena_storage::MemoryDataset;
use rena_world_api::spi::{
    ClockSpec, DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate, MechanismBundle,
    MechanismPatch, PerspectiveSpec, ProposalDecideAction, ProposalDecideRequest, ProposalPayload,
    ProposalQueryFilter, ProposalStatus, ProposalSubmitRequest, ProposalWorkAction,
    ProposalWorkRequest,
};
use rena_world_api::WorldEngine;
use std::collections::BTreeMap;
use std::sync::Arc;

fn narrative_and_supply_turtle() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:dual:> .
@prefix cog: <urn:rena:cognition:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

ex:Alice rdf:type ex:Actor ; ex:holdsAssertion ex:CluePublic .
ex:CluePublic a cog:Claim ; cog:truth "T" .
ex:SecretVaultClaim a cog:Claim ; cog:visibility "private" ; cog:truth "T" .
ex:SecretVault ex:secretCode "OPEN_SESAME_TOKEN_99" ; cog:visibility "private" .

ex:MainDepot rdf:type ex:Depot ; ex:stock "100.0"^^xsd:double .
"#
}

fn supply_base_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "dual-domain-supply".into(),
        dimensions: DimensionsSpec {
            base: vec!["day".into()],
            ..DimensionsSpec::default()
        },
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "base_drain".into(),
            description: "Daily grain drain".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Depot".into(),
                ..Default::default()
            },
            outflow: Some(FlowEndpoint {
                target: "depot".into(),
                stock: "ex:stock".into(),
            }),
            rate_expression: "5.0[1/day]".into(),
            rate_unit: "1/day".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn t07_dual_domain_narrative_stage_and_supply_mechanism_patch_airlock() {
    let ds = Arc::new(MemoryDataset::new(1));
    let engine = WorldEngine::from_dataset(ds);
    let world = "dual";
    let branch = "main";
    let h0 = engine
        .init_branch_from_turtle(
            world,
            branch,
            narrative_and_supply_turtle(),
            Some(supply_base_bundle()),
        )
        .unwrap();

    // -------------------------------------------------------------------------
    // Tier-1 Narrative Domain: UNFOUNDED_REVEAL fails Verify with sanitized diagnostics
    // -------------------------------------------------------------------------
    let bad_narr = engine
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-narr-bad".into()),
                payload: ProposalPayload::StageTurtle {
                    perspective: PerspectiveSpec::Actor {
                        actor: "urn:test:dual:Alice".into(),
                    },
                    turtle: Some(
                        "@prefix ex: <urn:test:dual:> .\nex:Alice ex:whisper \"x\" .\n".into(),
                    ),
                    revealed_claims: vec!["urn:test:dual:SecretVaultClaim".into()],
                    aliases: BTreeMap::new(),
                    partial_admit: false,
                    extra_roots: Vec::new(),
                },
                idempotency_key: None,
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T09:00:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(bad_narr.status, ProposalStatus::Draft);

    let failed_verify = engine
        .work_proposal(
            world,
            branch,
            "prop-narr-bad",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Verify,
                anchored_at: Some("2026-12-04T09:01:00Z".into()),
                actor: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(failed_verify.status, ProposalStatus::Draft);
    assert!(
        failed_verify
            .diagnostics
            .iter()
            .any(|d| d.code == "UNFOUNDED_REVEAL"),
        "expected UNFOUNDED_REVEAL diagnostic, got {:?}",
        failed_verify.diagnostics
    );
    let diag_json = serde_json::to_string(&failed_verify.diagnostics).unwrap();
    assert!(
        !diag_json.contains("OPEN_SESAME_TOKEN_99"),
        "diagnostics must be sanitized for Actor perspective"
    );

    // Valid Tier-1 Narrative StageTurtle: Verify -> Rehearse (ScratchWorld, 0 webhook) -> Approve -> Commit -> Revert
    let _good_narr = engine
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-narr-ok".into()),
                payload: ProposalPayload::StageTurtle {
                    perspective: PerspectiveSpec::Actor {
                        actor: "urn:test:dual:Alice".into(),
                    },
                    turtle: Some(
                        "@prefix ex: <urn:test:dual:> .\nex:Alice ex:notes ex:CluePublic .\n"
                            .into(),
                    ),
                    revealed_claims: Vec::new(),
                    aliases: BTreeMap::new(),
                    partial_admit: false,
                    extra_roots: Vec::new(),
                },
                idempotency_key: Some("narr-ok-sub".into()),
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T09:02:00Z".into()),
                created_by: Some("writer".into()),
            },
        )
        .unwrap();
    let v1 = engine
        .work_proposal(
            world,
            branch,
            "prop-narr-ok",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Verify,
                anchored_at: Some("2026-12-04T09:02:30Z".into()),
                actor: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(v1.status, ProposalStatus::Verified);

    let r1 = engine
        .work_proposal(
            world,
            branch,
            "prop-narr-ok",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Rehearse,
                anchored_at: Some("2026-12-04T09:03:00Z".into()),
                actor: Some("writer".into()),
            },
        )
        .unwrap();
    assert_eq!(r1.status, ProposalStatus::Rehearsed);
    let r1_sum = r1.rehearsal_summary.as_ref().unwrap();
    assert_eq!(r1_sum["kind"], "stage_turtle");
    assert_eq!(r1_sum["webhooks_emitted"], 0);
    assert_eq!(
        engine
            .snapshot(&world.into(), &branch.into())
            .unwrap()
            .head_digest(),
        &h0,
        "Rehearse on ScratchWorld must NOT alter main head_digest"
    );

    let a1 = engine
        .decide_proposal(
            world,
            branch,
            "prop-narr-ok",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-04T09:04:00Z".into()),
                decided_by: Some("editor".into()),
                reason: Some("canonical narrative event".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    assert_eq!(a1.status, ProposalStatus::Approved);

    let c1 = engine
        .decide_proposal(
            world,
            branch,
            "prop-narr-ok",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-04T09:05:00Z".into()),
                decided_by: Some("editor".into()),
                reason: Some("commit story beat".into()),
                idempotency_key: Some("narr-ok-commit".into()),
            },
        )
        .unwrap();
    assert_eq!(c1.status, ProposalStatus::Committed);
    let exec_narr = c1.committed_exec_id.clone().unwrap();
    let rev_narr = engine
        .revert_commit(
            &world.into(),
            &branch.into(),
            &exec_narr,
            Some("editor"),
            Some("2026-12-04T09:05:30Z"),
        )
        .unwrap();
    assert_eq!(rev_narr.restored_head, h0);

    // -------------------------------------------------------------------------
    // Tier-2 Business-Ops / Supply Domain: MechanismPatch Verify -> Rehearse -> Approve -> Commit -> Revert
    // -------------------------------------------------------------------------
    let supply_patch = MechanismPatch {
        patch_id: "emergency-resupply".into(),
        added_flows: vec![FlowTemplate {
            id: "emergency_inflow".into(),
            description: "Emergency supply convoy".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Depot".into(),
                ..Default::default()
            },
            inflow: Some(FlowEndpoint {
                target: "depot".into(),
                stock: "ex:stock".into(),
            }),
            rate_expression: "12.0[1/day]".into(),
            rate_unit: "1/day".into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let _sub_patch = engine
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-supply-1".into()),
                payload: ProposalPayload::MechanismPatch {
                    patch: supply_patch,
                    probe_horizon: Some(2.0),
                },
                idempotency_key: Some("supply-sub".into()),
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-04T09:10:00Z".into()),
                created_by: Some("ops-analyst".into()),
            },
        )
        .unwrap();

    let pv = engine
        .work_proposal(
            world,
            branch,
            "prop-supply-1",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Verify,
                anchored_at: Some("2026-12-04T09:10:30Z".into()),
                actor: Some("ops-analyst".into()),
            },
        )
        .unwrap();
    assert_eq!(
        pv.status,
        ProposalStatus::Verified,
        "patch verify diagnostics: {:?}",
        pv.diagnostics
    );

    let pr = engine
        .work_proposal(
            world,
            branch,
            "prop-supply-1",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Rehearse,
                anchored_at: Some("2026-12-04T09:11:00Z".into()),
                actor: Some("ops-analyst".into()),
            },
        )
        .unwrap();
    assert_eq!(pr.status, ProposalStatus::Rehearsed);
    let pr_sum = pr.rehearsal_summary.as_ref().unwrap();
    assert_eq!(pr_sum["kind"], "mechanism_patch");
    assert_eq!(pr_sum["webhooks_emitted"], 0);
    assert!(pr_sum.get("trajectory_diff").is_some());
    assert_eq!(
        engine
            .snapshot(&world.into(), &branch.into())
            .unwrap()
            .head_digest(),
        &h0,
        "MechanismPatch rehearsal must NOT mutate main branch"
    );

    let pa = engine
        .decide_proposal(
            world,
            branch,
            "prop-supply-1",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-04T09:12:00Z".into()),
                decided_by: Some("ops-admin".into()),
                reason: Some("approved supply patch".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    assert_eq!(pa.status, ProposalStatus::Approved);

    let pc = engine
        .decide_proposal(
            world,
            branch,
            "prop-supply-1",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-04T09:13:00Z".into()),
                decided_by: Some("ops-admin".into()),
                reason: Some("deploy emergency convoy".into()),
                idempotency_key: Some("supply-commit".into()),
            },
        )
        .unwrap();
    assert_eq!(pc.status, ProposalStatus::Committed);
    let exec_supply = pc.committed_exec_id.clone().unwrap();
    assert_eq!(
        engine
            .snapshot(&world.into(), &branch.into())
            .unwrap()
            .mechanisms()
            .map(|m| m.flow_templates.len()),
        Some(2)
    );

    // Revert MechanismPatch commit -> :state & :schema restored to h0 (1 flow), :proposals keeps both Committed records!
    let rev_supply = engine
        .revert_commit(
            &world.into(),
            &branch.into(),
            &exec_supply,
            Some("ops-admin"),
            Some("2026-12-04T09:14:00Z"),
        )
        .unwrap();
    assert_eq!(rev_supply.restored_head, h0);
    assert_eq!(
        engine
            .snapshot(&world.into(), &branch.into())
            .unwrap()
            .mechanisms()
            .map(|m| m.flow_templates.len()),
        Some(1)
    );

    let all_props = engine
        .query_proposals(world, branch, &ProposalQueryFilter::default())
        .unwrap();
    let committed_ids: Vec<&str> = all_props
        .iter()
        .filter(|r| r.status == ProposalStatus::Committed)
        .map(|r| r.proposal_id.as_str())
        .collect();
    assert!(committed_ids.contains(&"prop-narr-ok"));
    assert!(committed_ids.contains(&"prop-supply-1"));
}

#[test]
fn t01_t03_t06_same_timestamp_repeated_actions_and_proposal_stale_reverify_commit_cold_reopen() {
    use rena_storage::DiskDataset;
    use rena_world_api::spi::{
        ActionArgValue, ActionInvocation, ActionParamSpec, ActionSchema, AnchorSpec, GraphEffect,
        IntegrationBudget, SpiError,
    };
    use rena_world_store_rdf::{DynRdfProposalExt, ProposalWorkUpdate, RdfWorldStore};

    let dir = std::env::temp_dir().join(format!("rena_p2_2b_t01_t06_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let world = "t01t06";
    let branch = "main";
    let ttl = br#"
@prefix ex: <urn:test:t01t06:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:Hero a ex:Actor ; ex:mana "50.0"^^xsd:double .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "t01-t06-same-ts".into(),
        dimensions: DimensionsSpec {
            base: vec!["mana".into(), "day".into()],
            ..Default::default()
        },
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "mana_regen".into(),
            description: "Mana flow".into(),
            match_spec: FlowMatch {
                entity_type: "ex:Actor".into(),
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
        action_schemas: vec![ActionSchema {
            id: "ChannelMana".into(),
            parameters: vec![ActionParamSpec::new("actor", "ex:Actor")],
            preconditions: vec!["actor.mana >= 0.0[mana]".into()],
            effects: vec![GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "ex:mana".into(),
                delta: Some(5.0),
                delta_param: None,
                delta_factor: None,
            }],
            ..Default::default()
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
    };

    let mem = WorldEngine::open_memory();
    let h0_mem = mem
        .init_branch_from_turtle(world, branch, ttl, Some(bundle.clone()))
        .unwrap();

    let ds = Arc::new(DiskDataset::open(&dir, 4).unwrap());
    let engine = WorldEngine::from_dataset(Arc::clone(&ds));
    let h0_rdf = engine
        .init_branch_from_turtle(world, branch, ttl, Some(bundle.clone()))
        .unwrap();
    assert_eq!(h0_mem, h0_rdf);

    let inv = ActionInvocation {
        schema_id: "ChannelMana".into(),
        actor: "ex:Hero".into(),
        args: BTreeMap::from([("actor".into(), ActionArgValue::Symbol("ex:Hero".into()))]),
    };

    // Execute ChannelMana 3 consecutive times at t=0.0 on BOTH RDF DiskDataset and Memory stores.
    let mut latest_rdf_head = h0_rdf;
    for step_idx in 1..=3 {
        let op = format!("op-mana-{step_idx}");
        let rc_mem = mem
            .step_action(
                &world.into(),
                &branch.into(),
                &inv,
                &bundle.action_schemas,
                &op,
            )
            .unwrap();
        let rc_rdf = engine
            .step_action(
                &world.into(),
                &branch.into(),
                &inv,
                &bundle.action_schemas,
                &op,
            )
            .unwrap();
        assert_eq!(rc_mem.new_head, rc_rdf.new_head);
        let snap_rdf = engine.snapshot(&world.into(), &branch.into()).unwrap();
        let meta_rdf = engine.branch_metadata(world, branch).unwrap();
        assert_eq!(meta_rdf.head_digest, *snap_rdf.head_digest());
        assert_eq!(snap_rdf.events().len(), step_idx);
        latest_rdf_head = rc_rdf.new_head;
    }

    // Rehearse after repeated same-timestamp actions also works without duplicate event_id rejection.
    let grounded = engine
        .ground_actions_for(
            &world.into(),
            &branch.into(),
            &"ex:Hero".into(),
            &bundle.action_schemas,
        )
        .unwrap();
    let previews = engine
        .preview_actions_for(
            &world.into(),
            &branch.into(),
            &"ex:Hero".into(),
            &grounded,
            0.0,
            &IntegrationBudget::default(),
        )
        .unwrap();
    assert!(!previews.is_empty());

    // Cold reopen DiskDataset and confirm head_digest & all 3 disambiguated events survive losslessly.
    drop(engine);
    drop(ds);
    let ds2 = Arc::new(DiskDataset::open(&dir, 4).unwrap());
    let engine2 = WorldEngine::from_dataset(Arc::clone(&ds2));
    let cold_snap = engine2.snapshot(&world.into(), &branch.into()).unwrap();
    let cold_meta = engine2.branch_metadata(world, branch).unwrap();
    assert_eq!(cold_meta.head_digest, latest_rdf_head);
    assert_eq!(cold_snap.head_digest(), &latest_rdf_head);
    let ev_ids: Vec<String> = cold_snap.events().into_iter().map(|e| e.event_id).collect();
    assert_eq!(
        ev_ids,
        vec![
            "act:ChannelMana:0",
            "act:ChannelMana:0.s000002",
            "act:ChannelMana:0.s000003"
        ]
    );

    // Submit proposal at h3, Verify, advance head with 4th same-ts ChannelMana, observe non-identical Stale error, Reverify -> Approve -> Commit.
    let sub = engine2
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-t4-flow".into()),
                payload: ProposalPayload::StageTurtle {
                    perspective: PerspectiveSpec::Omniscient,
                    turtle: Some(
                        "@prefix ex: <urn:test:t01t06:> .\nex:Hero ex:titleTag \"Cleared\" .\n"
                            .into(),
                    ),
                    revealed_claims: Vec::new(),
                    aliases: BTreeMap::new(),
                    partial_admit: false,
                    extra_roots: Vec::new(),
                },
                idempotency_key: Some("idem-t4-sub".into()),
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-05T10:00:00Z".into()),
                created_by: Some("agent1".into()),
            },
        )
        .unwrap();
    assert_eq!(sub.base_head, latest_rdf_head);

    let verified = engine2
        .work_proposal(
            world,
            branch,
            "prop-t4-flow",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Verify,
                anchored_at: Some("2026-12-05T10:01:00Z".into()),
                actor: Some("agent1".into()),
            },
        )
        .unwrap();
    assert_eq!(verified.status, ProposalStatus::Verified);

    let rc4 = engine2
        .step_action(
            &world.into(),
            &branch.into(),
            &inv,
            &bundle.action_schemas,
            "op-mana-4",
        )
        .unwrap();
    assert_ne!(rc4.new_head, latest_rdf_head);

    let approve_stale = engine2
        .decide_proposal(
            world,
            branch,
            "prop-t4-flow",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-05T10:02:00Z".into()),
                decided_by: Some("admin".into()),
                reason: None,
                idempotency_key: None,
            },
        )
        .unwrap_err();
    match approve_stale {
        SpiError::ProposalStale {
            base_head,
            current_head,
            ..
        } => {
            assert_eq!(base_head, latest_rdf_head);
            assert_eq!(current_head, rc4.new_head);
            assert_ne!(base_head, current_head);
        }
        other => panic!("expected ProposalStale, got {other:?}"),
    }

    // Direct Store check (T-06): mismatched observed_base_head reports actual mismatch, never equal hashes.
    let _obs_probe = engine2
        .submit_proposal(
            world,
            branch,
            &ProposalSubmitRequest {
                proposal_id: Some("prop-obs-mismatch".into()),
                payload: ProposalPayload::StageTurtle {
                    perspective: PerspectiveSpec::Omniscient,
                    turtle: Some(
                        "@prefix ex: <urn:test:t01t06:> .\nex:Hero ex:flag \"ok\" .\n".into(),
                    ),
                    revealed_claims: Vec::new(),
                    aliases: BTreeMap::new(),
                    partial_admit: false,
                    extra_roots: Vec::new(),
                },
                idempotency_key: Some("idem-obs-mismatch".into()),
                ttl_seconds: Some(3600),
                anchored_at: Some("2026-12-05T10:02:10Z".into()),
                created_by: Some("agent1".into()),
            },
        )
        .unwrap();
    let rdf_store = RdfWorldStore::new(Arc::clone(&ds2));
    let stale_obs = rdf_store
        .apply_proposal_work(
            world,
            branch,
            "prop-obs-mismatch",
            &ProposalWorkUpdate {
                action: ProposalWorkAction::Verify,
                anchored_at: "2026-12-05T10:02:20Z".into(),
                actor: Some("agent1".into()),
                observed_base_head: "v2:wrong_observed_head".into(),
                verified_ok: true,
                diagnostics: Vec::new(),
                rehearsal_summary: None,
            },
        )
        .unwrap_err();
    match stale_obs {
        SpiError::ProposalStale {
            base_head,
            current_head,
            ..
        } => {
            assert_eq!(base_head, "v2:wrong_observed_head");
            assert_eq!(current_head, rc4.new_head);
            assert_ne!(base_head, current_head);
        }
        other => panic!("expected ProposalStale with observed_base_head, got {other:?}"),
    }

    // Reverify -> Approve -> Commit succeeds end-to-end.
    let rev = engine2
        .work_proposal(
            world,
            branch,
            "prop-t4-flow",
            &ProposalWorkRequest {
                action: ProposalWorkAction::Reverify,
                anchored_at: Some("2026-12-05T10:03:00Z".into()),
                actor: Some("agent1".into()),
            },
        )
        .unwrap();
    assert_eq!(rev.status, ProposalStatus::Verified);
    assert_eq!(rev.base_head, rc4.new_head);

    let appr = engine2
        .decide_proposal(
            world,
            branch,
            "prop-t4-flow",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Approve,
                anchored_at: Some("2026-12-05T10:04:00Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("reverified ok".into()),
                idempotency_key: None,
            },
        )
        .unwrap();
    assert_eq!(appr.status, ProposalStatus::Approved);

    let comm = engine2
        .decide_proposal(
            world,
            branch,
            "prop-t4-flow",
            &ProposalDecideRequest {
                action: ProposalDecideAction::Commit,
                anchored_at: Some("2026-12-05T10:05:00Z".into()),
                decided_by: Some("admin".into()),
                reason: Some("commit after same-ts steps".into()),
                idempotency_key: Some("idem-t4-commit".into()),
            },
        )
        .unwrap();
    assert_eq!(comm.status, ProposalStatus::Committed);

    drop(engine2);
    drop(ds2);
    let _ = std::fs::remove_dir_all(&dir);
}
