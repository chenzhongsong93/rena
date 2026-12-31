mod common;
use common::archive::{
    archive_turn_spec, archive_variants_v1, build_archive_mechanisms, build_archive_turtle,
};
use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_planner::{BeamHybridPlanner, TurnSearchOutcome};
use rena_world_spi::{
    ActionParamSpec, ActionSchema, ClockSpec, DimensionsSpec, FlowMatch, GoalSpec, GraphEffect,
    HybridPlanner, MechanismBundle, PlanSearchResult, SearchBudget, WorldStore,
};
use rena_world_store_mem::MemoryWorldStore;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

fn make_planner() -> BeamHybridPlanner {
    BeamHybridPlanner::new(
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    )
}

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("world-benchmarks-v1")
        .join(rel)
}

#[test]
fn archive_7_variants_solves_all_5_feasible_proves_v07_unreachable_and_keeps_scratch_clean() {
    let planner = make_planner();
    let store = MemoryWorldStore::new();
    let budget = SearchBudget {
        max_depth: 8,
        beam_width: 70,
        max_expansions: 50_000,
    };

    let mut feasible_ids = Vec::new();
    let mut results = BTreeMap::new();

    for v in archive_variants_v1() {
        let ttl = build_archive_turtle(&v);
        let bundle = build_archive_mechanisms(&v);
        let world_id = format!("w-{}", v.id);
        let branch_id = "main".to_string();
        let h0 = store
            .init_branch_from_turtle(&world_id, &branch_id, &ttl, Some(bundle))
            .unwrap();
        let view = store.snapshot(&world_id, &branch_id).unwrap();
        let scratch = store.fork_scratch(view.as_ref()).unwrap();
        let spec = archive_turn_spec(&v);

        let outcome = planner
            .search_multi_actor_turns(scratch.as_ref(), &spec, &budget)
            .unwrap();

        // Scratch & authoritative store remain completely untouched.
        assert_eq!(scratch.view().head_digest(), &h0);
        assert_eq!(
            store.snapshot(&world_id, &branch_id).unwrap().head_digest(),
            &h0
        );

        match outcome {
            TurnSearchOutcome::Feasible(witnesses) => {
                assert!(!witnesses.is_empty(), "{} returned empty witnesses", v.id);
                let best = &witnesses[0];
                let replay_scalars = planner
                    .verify_turn_witness(scratch.as_ref(), &spec, best)
                    .unwrap_or_else(|e| {
                        panic!("{} best witness failed replay verification: {e}", v.id)
                    });
                let delivered = replay_scalars
                    .get("ar:manifest.delivered")
                    .copied()
                    .unwrap_or(0.0);
                assert!(
                    delivered >= 1.0 - 1e-9,
                    "{} witness failed delivered >= 1.0 (got {delivered})",
                    v.id
                );
                feasible_ids.push(v.id.clone());
                results.insert(
                    v.id.clone(),
                    format!(
                        "FEASIBLE(steps={}, found={})",
                        best.steps.len(),
                        witnesses.len()
                    ),
                );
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
                        "V07 must cite unsatisfied schema precondition bottleneck: {core:?}"
                    );
                }
                results.insert(
                    v.id.clone(),
                    format!("UNREACHABLE({:?})", core.blocked_rules),
                );
            }
        }
    }

    assert_eq!(
        feasible_ids,
        vec!["V02", "V03", "V04", "V05", "V06"],
        "expected 5/5 solvable Midnight Archive variants solved; map={results:?}"
    );
    eprintln!("ARCHIVE_V1_RESULTS={results:?}");
    assert!(
        results["V07"].starts_with("UNREACHABLE"),
        "V07 must be provably unreachable: {results:?}"
    );
    assert!(
        results["V01"].starts_with("UNREACHABLE"),
        "V01 high backlog expected horizon-unreachable without mechanism change: {results:?}"
    );
}

#[test]
fn guandu_counterfactual_planner_finds_witness_and_discovers_block_route_bifurcation() {
    let ttl = std::fs::read(fixture_path("guandu-supply-v1/world.ttl")).unwrap();
    let mech_raw =
        std::fs::read_to_string(fixture_path("guandu-supply-v1/mechanisms.json")).unwrap();
    let bundle: MechanismBundle = serde_json::from_str(&mech_raw).unwrap();

    let store = MemoryWorldStore::new();
    let planner = make_planner();
    store
        .init_branch_from_turtle("guandu", "s2", &ttl, Some(bundle))
        .unwrap();
    // Apply S2 Ju Shou counterfactual overrides blocking canon RaidDepot(5000).
    store
        .overwrite_double_property("guandu", "s2", "gd:WuchaoDepot", "gd:garrison", 30000.0)
        .unwrap();
    store
        .overwrite_double_property("guandu", "s2", "gd:WuchaoDepot", "gd:alertness", 60.0)
        .unwrap();
    let h0 = store
        .overwrite_double_property("guandu", "s2", "gd:YuanYangwuCamp", "gd:troops", 80000.0)
        .unwrap();

    let view = store.snapshot(&"guandu".into(), &"s2".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    // 1. Bifurcation probe must rank BlockRoute at the top of critical tipping points.
    let tips = planner
        .probe_bifurcations(
            scratch.as_mut(),
            20.0,
            &SearchBudget {
                max_depth: 2,
                beam_width: 8,
                max_expansions: 16,
            },
        )
        .unwrap();
    assert!(
        !tips.is_empty(),
        "expected non-empty tipping points on Guandu S2"
    );
    assert!(
        tips.iter()
            .any(|t| t.intervention_summary.contains("BlockRoute")),
        "expected BlockRoute to be discovered as critical tipping point: {tips:?}"
    );

    // 2. Hybrid witness search must bypass infeasible RaidDepot and solve S2 goal cleanly.
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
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
    match res {
        PlanSearchResult::FeasibleWitnesses(paths) => {
            eprintln!("GUANDU_S2_WITNESSES={paths:?}");
            assert!(!paths.is_empty());
            assert!(
                paths[0].iter().any(|s| s.contains("BlockRoute")),
                "expected S2 counterfactual witness to cut supply topology: {:?}",
                paths[0]
            );
            assert!(
                !paths[0].iter().any(|s| s.contains("RaidDepot")),
                "S2 witness must not use infeasible RaidDepot(5000): {:?}",
                paths[0]
            );
        }
        other => panic!("expected FeasibleWitnesses on Guandu S2, got {other:?}"),
    }

    assert_eq!(
        store
            .snapshot(&"guandu".into(), &"s2".into())
            .unwrap()
            .head_digest(),
        &h0
    );
}

fn build_escape_room_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "escape-room-planner-test".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.5,
            horizon_days: 15.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![
            ActionSchema {
                id: "MoveThroughDoor".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "esc:Actor"),
                    ActionParamSpec::new("door", "esc:Door"),
                ],
                preconditions: vec![
                    "actor.atLocation == door.fromLocation".into(),
                    "door.lockState == esc:Unlocked".into(),
                ],
                effects: vec![GraphEffect::SetProperty {
                    target: "actor".into(),
                    predicate: "esc:atLocation".into(),
                    value: "door.toLocation".into(),
                }],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "MoveBackThroughDoor".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "esc:Actor"),
                    ActionParamSpec::new("door", "esc:Door"),
                ],
                preconditions: vec![
                    "actor.atLocation == door.toLocation".into(),
                    "door.bidirectional == esc:True".into(),
                    "door.lockState == esc:Unlocked".into(),
                ],
                effects: vec![GraphEffect::SetProperty {
                    target: "actor".into(),
                    predicate: "esc:atLocation".into(),
                    value: "door.fromLocation".into(),
                }],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "PickUpItem".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "esc:Actor"),
                    ActionParamSpec::new("item", "esc:Item"),
                ],
                preconditions: vec![
                    "item.atLocation == actor.atLocation".into(),
                    "item.owner == esc:NoOwner".into(),
                ],
                effects: vec![
                    GraphEffect::SetProperty {
                        target: "item".into(),
                        predicate: "esc:owner".into(),
                        value: "actor".into(),
                    },
                    GraphEffect::SetProperty {
                        target: "item".into(),
                        predicate: "esc:atLocation".into(),
                        value: "esc:Carried".into(),
                    },
                ],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "UnlockDoorWithItem".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "esc:Actor"),
                    ActionParamSpec::new("door", "esc:Door"),
                    ActionParamSpec::new("item", "esc:Item"),
                ],
                preconditions: vec![
                    "actor.atLocation == door.fromLocation".into(),
                    "door.lockState == esc:Locked".into(),
                    "door.requiredKey == item".into(),
                    "item.owner == actor".into(),
                ],
                effects: vec![GraphEffect::SetProperty {
                    target: "door".into(),
                    predicate: "esc:lockState".into(),
                    value: "esc:Unlocked".into(),
                }],
                ..ActionSchema::default()
            },
        ],
        ..MechanismBundle::default()
    }
}

#[test]
fn escape_room_multi_step_witness_and_softlock_key_trapped_diagnostic() {
    let solvable_ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix esc: <urn:rena:escape:> .

esc:Player a esc:Actor ;
    esc:atLocation esc:Hall .
esc:Hall a esc:Location .
esc:Study a esc:Location .
esc:Vault a esc:Location .
esc:StudyDoor a esc:Door ;
    esc:fromLocation esc:Hall ;
    esc:toLocation esc:Study ;
    esc:bidirectional esc:True ;
    esc:lockState esc:Unlocked .
esc:VaultDoor a esc:Door ;
    esc:fromLocation esc:Hall ;
    esc:toLocation esc:Vault ;
    esc:bidirectional esc:False ;
    esc:lockState esc:Locked ;
    esc:requiredKey esc:VaultKey .
esc:VaultKey a esc:Item ;
    esc:atLocation esc:Study ;
    esc:owner esc:NoOwner .
"#;

    let bundle = build_escape_room_bundle();
    let store = MemoryWorldStore::new();
    let planner = make_planner();
    store
        .init_branch_from_turtle("escape", "solvable", solvable_ttl, Some(bundle.clone()))
        .unwrap();
    let view = store
        .snapshot(&"escape".into(), &"solvable".into())
        .unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();
    let goal = GoalSpec {
        target_expression: "esc:Player.atLocation == esc:Vault".into(),
        horizon: 10.0,
        ..GoalSpec::default()
    };
    let budget = SearchBudget {
        max_depth: 8,
        beam_width: 24,
        max_expansions: 500,
    };
    let PlanSearchResult::FeasibleWitnesses(paths) = planner
        .search_witnesses(scratch.as_mut(), &goal, &budget)
        .unwrap()
    else {
        panic!("solvable escape room must yield FeasibleWitnesses");
    };
    assert!(paths[0].iter().any(|s| s.contains("PickUpItem")));
    assert!(paths[0].iter().any(|s| s.contains("UnlockDoorWithItem")));

    // Now place VaultKey inside the locked Vault itself -> softlock!
    let softlock_ttl = String::from_utf8(solvable_ttl.to_vec()).unwrap().replace(
        "esc:VaultKey a esc:Item ;\n    esc:atLocation esc:Study ;",
        "esc:VaultKey a esc:Item ;\n    esc:atLocation esc:Vault ;",
    );
    store
        .init_branch_from_turtle("escape", "softlock", softlock_ttl.as_bytes(), Some(bundle))
        .unwrap();
    let sl_view = store
        .snapshot(&"escape".into(), &"softlock".into())
        .unwrap();
    let mut sl_scratch = store.fork_scratch(sl_view.as_ref()).unwrap();
    let sl_res = planner
        .search_witnesses(sl_scratch.as_mut(), &goal, &budget)
        .unwrap();
    match sl_res {
        PlanSearchResult::Unreachable(core) => {
            assert!(
                !core.blocked_rules.is_empty()
                    && core
                        .blocked_rules
                        .iter()
                        .any(|r| r.starts_with("symbolic_guard:")),
                "expected generic symbolic_guard in blocked_rules: {core:?}"
            );
        }
        other => panic!("expected Unreachable(BottleneckCore) for softlock, got {other:?}"),
    }
}

#[test]
fn epistemic_claim_goal_plans_clue_inspection_and_conflict_exposure() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix cog: <urn:rena:cognition:> .
@prefix mm: <urn:rena:mystery:> .

mm:Detective a mm:Actor ;
    mm:atLocation mm:Foyer .
mm:Suspect a mm:Actor ;
    mm:atLocation mm:Study .
mm:Foyer a mm:Location .
mm:Study a mm:Location .
mm:StudyDoor a mm:Door ;
    mm:fromLocation mm:Foyer ;
    mm:toLocation mm:Study ;
    mm:bidirectional mm:True ;
    mm:lockState mm:Unlocked .
mm:ForgedLedger a mm:Clue, cog:Claim ;
    mm:atLocation mm:Study ;
    mm:discoverableTruth "F" ;
    cog:worldTruth "F" .
mm:EpSuspect a cog:Assertion ;
    cog:holder mm:Suspect ;
    cog:kind "Belief" ;
    cog:claim mm:ForgedLedger ;
    cog:truth "T" .
"#;

    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "epistemic-goal-test".into(),
        dimensions: DimensionsSpec::default(),
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 1.0,
            horizon_days: 10.0,
        },
        flow_templates: vec![],
        threshold_rules: vec![],
        action_schemas: vec![
            ActionSchema {
                id: "MoveThroughDoor".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "mm:Actor"),
                    ActionParamSpec::new("door", "mm:Door"),
                ],
                preconditions: vec![
                    "actor.atLocation == door.fromLocation".into(),
                    "door.lockState == mm:Unlocked".into(),
                ],
                effects: vec![GraphEffect::SetProperty {
                    target: "actor".into(),
                    predicate: "mm:atLocation".into(),
                    value: "door.toLocation".into(),
                }],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "InspectClue".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "mm:Actor"),
                    ActionParamSpec::new("clue", "mm:Clue"),
                ],
                preconditions: vec![
                    "clue.atLocation == actor.atLocation".into(),
                    "actor_holds_claim(actor, clue) != C".into(),
                ],
                effects: vec![GraphEffect::RecordReport {
                    holder: "actor".into(),
                    claim: "clue".into(),
                    truth: "clue.discoverableTruth".into(),
                    source: "clue".into(),
                }],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "ShareClaim".into(),
                parameters: vec![
                    ActionParamSpec::new("sender", "mm:Actor"),
                    ActionParamSpec::new("recipient", "mm:Actor"),
                    ActionParamSpec::new("claim", "cog:Claim"),
                    ActionParamSpec::new("truth", "Truth4"),
                ],
                preconditions: vec![
                    "sender != recipient".into(),
                    "sender_has_cognition(sender, claim) == truth".into(),
                ],
                effects: vec![GraphEffect::RecordReport {
                    holder: "recipient".into(),
                    claim: "claim".into(),
                    truth: "truth".into(),
                    source: "sender".into(),
                }],
                ..ActionSchema::default()
            },
        ],
        ..MechanismBundle::default()
    };

    let _unused_flow_match: Option<FlowMatch> = None;
    let store = MemoryWorldStore::new();
    let planner = make_planner();
    store
        .init_branch_from_turtle("mm", "main", ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"mm".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "claim(mm:Detective, mm:ForgedLedger) == C".into(),
                horizon: 10.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 4,
                beam_width: 16,
                max_expansions: 200,
            },
        )
        .unwrap();
    match res {
        PlanSearchResult::FeasibleWitnesses(paths) => {
            assert!(paths[0].iter().any(|s| s.contains("InspectClue")));
            assert!(paths[0].iter().any(|s| s.contains("ShareClaim")));
        }
        other => panic!("expected FeasibleWitnesses exposing conflict C, got {other:?}"),
    }
}

#[test]
fn cyclic_room_movement_deduplicates_state_and_returns_softlock_instead_of_budget_exhaustion() {
    let cyclic_softlock_ttl = br#"
@prefix esc: <urn:rena:escape:> .

esc:Player a esc:Actor ;
    esc:atLocation esc:Hall .
esc:Hall a esc:Location .
esc:Study a esc:Location .
esc:Vault a esc:Location .
esc:StudyDoor a esc:Door ;
    esc:fromLocation esc:Hall ;
    esc:toLocation esc:Study ;
    esc:bidirectional esc:True ;
    esc:lockState esc:Unlocked .
esc:VaultDoor a esc:Door ;
    esc:fromLocation esc:Hall ;
    esc:toLocation esc:Vault ;
    esc:bidirectional esc:False ;
    esc:lockState esc:Locked ;
    esc:requiredKey esc:MasterFuse .
esc:MasterFuse a esc:Item ;
    esc:owner esc:NoOwner .
"#;

    let bundle = build_escape_room_bundle();
    let store = MemoryWorldStore::new();
    let planner = make_planner();
    store
        .init_branch_from_turtle("cyc", "main", cyclic_softlock_ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"cyc".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();
    // horizon=0.0 isolates discrete move cycling between Hall <-> Study without WAIT steps.
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "esc:Player.atLocation == esc:Vault".into(),
                horizon: 0.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 10,
                beam_width: 16,
                max_expansions: 100,
            },
        )
        .unwrap();
    match res {
        PlanSearchResult::Unreachable(core) => {
            assert!(
                !core.blocked_rules.is_empty()
                    && core
                        .blocked_rules
                        .iter()
                        .any(|r| r.starts_with("symbolic_guard:")),
                "expected generic symbolic_guard for cyclic softlock: {core:?}"
            );
        }
        other => panic!("expected clean Unreachable with key_unplaced softlock, got {other:?}"),
    }
}

#[test]
fn t04_planner_multi_actor_same_action_same_turn_disambiguates_events() {
    use rena_world_planner::{MultiActorTurnSpec, TurnActionOption, TurnActorSpec};
    use rena_world_spi::ActionArgValue;

    let ttl = br#"
@prefix mm: <urn:test:planner_dup:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
mm:A1 a mm:Worker ; mm:output "0.0"^^xsd:double .
mm:A2 a mm:Worker ; mm:output "0.0"^^xsd:double .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "t04-multi-actor-same-action".into(),
        dimensions: DimensionsSpec {
            base: vec!["unit".into(), "day".into()],
            ..Default::default()
        },
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.5,
            horizon_days: 4.0,
        },
        action_schemas: vec![ActionSchema {
            id: "BoostWorker".into(),
            parameters: vec![ActionParamSpec::new("actor", "mm:Worker")],
            preconditions: vec![],
            effects: vec![GraphEffect::JumpStock {
                target: "actor".into(),
                stock: "mm:output".into(),
                delta: Some(1.0),
                delta_param: None,
                delta_factor: None,
            }],
            ..Default::default()
        }],
        ..Default::default()
    };

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("pdup", "main", ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"pdup".into(), &"main".into()).unwrap();
    let scratch = store.fork_scratch(view.as_ref()).unwrap();
    let planner = make_planner();

    let spec = MultiActorTurnSpec {
        actors: vec![
            TurnActorSpec {
                actor_iri: "mm:A1".into(),
                options: vec![TurnActionOption {
                    label: "boost_a1".into(),
                    schema_id: "BoostWorker".into(),
                    args: BTreeMap::from([(
                        "actor".into(),
                        ActionArgValue::Symbol("mm:A1".into()),
                    )]),
                }],
            },
            TurnActorSpec {
                actor_iri: "mm:A2".into(),
                options: vec![TurnActionOption {
                    label: "boost_a2".into(),
                    schema_id: "BoostWorker".into(),
                    args: BTreeMap::from([(
                        "actor".into(),
                        ActionArgValue::Symbol("mm:A2".into()),
                    )]),
                }],
            },
        ],
        exclusive_schemas: vec![],
        phase_unlock_stock: None,
        guard_focus_pre_unlock: vec![],
        guard_focus_post_unlock: vec![],
        secondary_cost_props: vec![],
        tertiary_alarm_key: None,
        goal_expr: "mm:A1.output >= 2.0 && mm:A2.output >= 2.0".into(),
        step_duration: 0.0,
        max_turns: 3,
        max_solutions: 1,
    };

    let outcome = planner
        .search_multi_actor_turns(
            scratch.as_ref(),
            &spec,
            &SearchBudget {
                max_depth: 4,
                beam_width: 8,
                max_expansions: 32,
            },
        )
        .unwrap();
    match outcome {
        TurnSearchOutcome::Feasible(witnesses) => {
            assert!(!witnesses.is_empty());
            let scalars = planner
                .verify_turn_witness(scratch.as_ref(), &spec, &witnesses[0])
                .unwrap();
            assert!(
                scalars
                    .values()
                    .filter(|&&v| (v - 2.0).abs() < 1e-6)
                    .count()
                    >= 2,
                "expected both workers boosted to 2.0: {scalars:?}"
            );
        }
        other => panic!("expected Feasible multi-actor same-action witness, got {other:?}"),
    }
}
