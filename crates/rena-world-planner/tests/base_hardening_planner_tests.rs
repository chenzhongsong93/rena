use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_planner::BeamHybridPlanner;
use rena_world_spi::{
    ActionParamSpec, ActionSchema, ClockSpec, GoalSpec, GraphEffect, HybridPlanner,
    MechanismBundle, PlanSearchResult, SearchBudget, SpiError, WorldStore,
};
use rena_world_store_mem::MemoryWorldStore;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

fn make_planner() -> BeamHybridPlanner {
    BeamHybridPlanner::new(
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    )
}

fn fixture_dir(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("world-benchmarks-v1")
        .join(sub)
}

#[test]
fn probe_bifurcations_deduplicates_identical_grounded_actions() {
    let dir = fixture_dir("guandu-supply-v1");
    let ttl = std::fs::read(dir.join("world.ttl")).unwrap();
    let bundle: MechanismBundle =
        serde_json::from_str(&std::fs::read_to_string(dir.join("mechanisms.json")).unwrap())
            .unwrap();

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("gd", "main", &ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"gd".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let points = planner
        .probe_bifurcations(
            scratch.as_mut(),
            20.0,
            &SearchBudget {
                max_depth: 4,
                beam_width: 24,
                max_expansions: 500,
            },
        )
        .unwrap();
    assert!(!points.is_empty());
    let unique: BTreeSet<&str> = points
        .iter()
        .map(|p| p.intervention_summary.as_str())
        .collect();
    assert_eq!(
        unique.len(),
        points.len(),
        "probe_bifurcations must not return duplicate intervention summaries: {points:?}"
    );
}

#[test]
fn allowed_actors_excludes_enemy_self_sabotage_in_witness_search() {
    let dir = fixture_dir("guandu-supply-v1");
    let mut ttl = std::fs::read_to_string(dir.join("world.ttl")).unwrap();
    // Apply S2 reinforcement so RaidDepot(5000) is blocked cleanly.
    ttl = ttl
        .replace(
            "gd:WuchaoDepot a gd:SupplyDepot ;\n    gd:belongsTo gd:YuanFaction ;\n    gd:grainStock \"180000.0\"^^xsd:double ;\n    gd:grainUnit \"grain_dan\" ;\n    gd:garrison \"10000.0\"^^xsd:double ;\n    gd:alertness \"25.0\"^^xsd:double .",
            "gd:WuchaoDepot a gd:SupplyDepot ;\n    gd:belongsTo gd:YuanFaction ;\n    gd:grainStock \"180000.0\"^^xsd:double ;\n    gd:grainUnit \"grain_dan\" ;\n    gd:garrison \"30000.0\"^^xsd:double ;\n    gd:alertness \"60.0\"^^xsd:double .",
        )
        .replace(
            "gd:YuanYangwuCamp a gd:MilitaryCamp ;\n    gd:belongsTo gd:YuanFaction ;\n    gd:grainStock \"18000.0\"^^xsd:double ;\n    gd:grainUnit \"grain_dan\" ;\n    gd:troops \"100000.0\"^^xsd:double ;",
            "gd:YuanYangwuCamp a gd:MilitaryCamp ;\n    gd:belongsTo gd:YuanFaction ;\n    gd:grainStock \"18000.0\"^^xsd:double ;\n    gd:grainUnit \"grain_dan\" ;\n    gd:troops \"80000.0\"^^xsd:double ;",
        );
    let bundle: MechanismBundle =
        serde_json::from_str(&std::fs::read_to_string(dir.join("mechanisms.json")).unwrap())
            .unwrap();

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("gd-s2", "main", ttl.as_bytes(), Some(bundle))
        .unwrap();
    let view = store.snapshot(&"gd-s2".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "gd:YuanYangwuCamp.moraleState == gd:Panicking".into(),
                horizon: 16.0,
                allowed_actors: vec!["gd:CaoFaction".into()],
                exclude_schemas: vec![],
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
            assert!(!paths.is_empty());
            assert!(paths[0].iter().any(|s| s.contains("BlockRoute")));
            assert!(
                paths[0].iter().all(|s| !s.contains("YuanFaction")),
                "allowed_actors=[CaoFaction] must exclude enemy self-sabotage: {:?}",
                paths[0]
            );
        }
        other => panic!("expected FeasibleWitnesses, got {other:?}"),
    }
}

#[test]
fn exclude_schemas_blocks_disallowed_action_during_planning() {
    let dir = fixture_dir("guandu-supply-v1");
    let ttl = std::fs::read(dir.join("world.ttl")).unwrap();
    let bundle: MechanismBundle =
        serde_json::from_str(&std::fs::read_to_string(dir.join("mechanisms.json")).unwrap())
            .unwrap();

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("gd-excl", "main", &ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"gd-excl".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "gd:YuanYangwuCamp.moraleState == gd:Panicking".into(),
                horizon: 16.0,
                allowed_actors: vec!["gd:CaoFaction".into()],
                exclude_schemas: vec!["RaidDepot".into()],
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
            assert!(paths
                .iter()
                .all(|p| p.iter().all(|s| !s.starts_with("RaidDepot("))));
            assert!(paths[0].iter().any(|s| s.contains("BlockRoute")));
        }
        other => panic!("expected FeasibleWitnesses without RaidDepot, got {other:?}"),
    }
}

#[test]
fn issue140_custom_param_name_discovers_actor_and_finds_witness() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix t2: <https://rena.dev/t2/> .

t2:Room a t2:Location .
t2:Verifier a t2:Actor, t2:VerifierRole ;
    t2:atLocation t2:Room ;
    t2:status t2:Pending .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "issue140-custom-param".into(),
        clock: ClockSpec {
            time_unit: "hour".into(),
            integration_dt: 0.5,
            horizon_days: 5.0,
        },
        action_schemas: vec![ActionSchema {
            id: "Verify".into(),
            parameters: vec![ActionParamSpec::new("v", "t2:VerifierRole")],
            preconditions: vec!["v.status == t2:Pending".into()],
            effects: vec![GraphEffect::SetProperty {
                target: "v".into(),
                predicate: "t2:status".into(),
                value: "t2:Valid".into(),
            }],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    };

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("i140-custom", "main", ttl, Some(bundle))
        .unwrap();
    let view = store
        .snapshot(&"i140-custom".into(), &"main".into())
        .unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "t2:Verifier.status == t2:Valid".into(),
                horizon: 5.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 6,
                beam_width: 24,
                max_expansions: 500,
            },
        )
        .unwrap();
    match res {
        PlanSearchResult::FeasibleWitnesses(paths) => {
            assert!(!paths.is_empty());
            assert!(
                paths[0].iter().any(|s| s.contains("Verify(")),
                "expected Verify witness with parameter v: {paths:?}"
            );
        }
        other => panic!("expected FeasibleWitnesses for #140 repro, got {other:?}"),
    }
}

#[test]
fn issue140_non_first_actor_param_and_subclass_discovery() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix t2: <https://rena.dev/t2/> .

t2:Auditor rdfs:subClassOf t2:Actor .
t2:Doc1 a t2:Doc ;
    t2:state t2:Draft .
t2:Chief a t2:Auditor .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "issue140-subclass-nonfirst".into(),
        clock: ClockSpec::default(),
        action_schemas: vec![ActionSchema {
            id: "ApproveDoc".into(),
            parameters: vec![
                ActionParamSpec::new("doc", "t2:Doc"),
                ActionParamSpec::new("reviewer", "t2:Auditor"),
            ],
            preconditions: vec!["doc.state == t2:Draft".into()],
            effects: vec![GraphEffect::SetProperty {
                target: "doc".into(),
                predicate: "t2:state".into(),
                value: "t2:Approved".into(),
            }],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    };

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("i140-sub", "main", ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"i140-sub".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let res = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "t2:Doc1.state == t2:Approved".into(),
                horizon: 1.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 4,
                beam_width: 12,
                max_expansions: 100,
            },
        )
        .unwrap();
    match res {
        PlanSearchResult::FeasibleWitnesses(paths) => {
            assert!(paths[0].iter().any(|s| s.contains("ApproveDoc(")));
        }
        other => panic!("expected FeasibleWitnesses via non-first subclass param, got {other:?}"),
    }
}

#[test]
fn issue140_allowed_actors_enforced_for_custom_param_names() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix t2: <https://rena.dev/t2/> .

t2:Alice a t2:Actor, t2:VerifierRole ;
    t2:status t2:Locked ;
    t2:result t2:Pending .
t2:Bob a t2:Actor, t2:VerifierRole ;
    t2:status t2:Ready ;
    t2:result t2:Pending .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "issue140-acl-custom-param".into(),
        clock: ClockSpec::default(),
        action_schemas: vec![ActionSchema {
            id: "Verify".into(),
            parameters: vec![ActionParamSpec::new("reviewer", "t2:VerifierRole")],
            preconditions: vec!["reviewer.status == t2:Ready".into()],
            effects: vec![GraphEffect::SetProperty {
                target: "t2:Bob".into(),
                predicate: "t2:result".into(),
                value: "t2:Valid".into(),
            }],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    };

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("i140-acl", "main", ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"i140-acl".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let blocked = planner
        .search_witnesses(
            scratch.as_mut(),
            &GoalSpec {
                target_expression: "t2:Bob.result == t2:Valid".into(),
                horizon: 1.0,
                allowed_actors: vec!["t2:Alice".into()],
                exclude_schemas: vec![],
            },
            &SearchBudget {
                max_depth: 4,
                beam_width: 12,
                max_expansions: 100,
            },
        )
        .unwrap();
    assert!(
        matches!(blocked, PlanSearchResult::Unreachable(_)),
        "allowed_actors=[t2:Alice] must block Verify(reviewer=t2:Bob), got {blocked:?}"
    );
}

#[test]
fn issue140_zero_param_action_and_fail_closed_no_discoverable_actor() {
    let ttl_with_actor = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix cog: <urn:rena:cognition:> .
@prefix t2: <https://rena.dev/t2/> .

t2:Hero a t2:Actor .
t2:Alert a cog:Claim ;
    cog:worldTruth "F" .
t2:Flag a t2:Switch ;
    t2:armed t2:Off .
"#;
    let zero_param_bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "issue140-zero-param".into(),
        clock: ClockSpec::default(),
        action_schemas: vec![ActionSchema {
            id: "BroadcastAlert".into(),
            parameters: vec![],
            preconditions: vec![],
            effects: vec![GraphEffect::RecordReport {
                holder: "t2:Hero".into(),
                claim: "t2:Alert".into(),
                truth: "True".into(),
                source: "t2:Hero".into(),
            }],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    };

    let store = MemoryWorldStore::new();
    let planner = make_planner();
    store
        .init_branch_from_turtle(
            "i140-zero-ok",
            "main",
            ttl_with_actor,
            Some(zero_param_bundle.clone()),
        )
        .unwrap();
    let v_ok = store
        .snapshot(&"i140-zero-ok".into(), &"main".into())
        .unwrap();
    let mut s_ok = store.fork_scratch(v_ok.as_ref()).unwrap();
    let ok_res = planner
        .search_witnesses(
            s_ok.as_mut(),
            &GoalSpec {
                target_expression: "claim(t2:Hero, t2:Alert) == T".into(),
                horizon: 1.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 2,
                beam_width: 8,
                max_expansions: 32,
            },
        )
        .unwrap();
    assert!(
        matches!(ok_res, PlanSearchResult::FeasibleWitnesses(ref ws) if !ws.is_empty()),
        "0-param action with Actor entity must solve witness, got {ok_res:?}"
    );

    // 0-param without Actor entity -> Fail-Closed InvalidSchema(NoDiscoverableActor)
    let ttl_no_actor = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix t2: <https://rena.dev/t2/> .

t2:Flag a t2:Switch ;
    t2:armed t2:Off .
"#;
    store
        .init_branch_from_turtle(
            "i140-zero-empty",
            "main",
            ttl_no_actor,
            Some(zero_param_bundle),
        )
        .unwrap();
    let v_empty = store
        .snapshot(&"i140-zero-empty".into(), &"main".into())
        .unwrap();
    let mut s_empty = store.fork_scratch(v_empty.as_ref()).unwrap();
    let err_zero = planner
        .search_witnesses(
            s_empty.as_mut(),
            &GoalSpec {
                target_expression: "t2:Flag.armed == t2:On".into(),
                horizon: 1.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 2,
                beam_width: 8,
                max_expansions: 32,
            },
        )
        .unwrap_err();
    assert!(
        matches!(&err_zero, SpiError::InvalidSchema(msg) if msg.contains("NoDiscoverableActor")),
        "0-param without Actor must fail closed with InvalidSchema(NoDiscoverableActor), got {err_zero:?}"
    );

    // Parameter pointing to MissingRole even when t2:Hero exists -> Fail-Closed InvalidSchema(NoDiscoverableActor)
    let missing_role_bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "issue140-missing-role".into(),
        clock: ClockSpec::default(),
        action_schemas: vec![ActionSchema {
            id: "VerifyMissing".into(),
            parameters: vec![ActionParamSpec::new("v", "t2:MissingRole")],
            preconditions: vec![],
            effects: vec![GraphEffect::SetProperty {
                target: "t2:Flag".into(),
                predicate: "t2:armed".into(),
                value: "t2:On".into(),
            }],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    };
    store
        .init_branch_from_turtle(
            "i140-missing-role",
            "main",
            ttl_with_actor,
            Some(missing_role_bundle),
        )
        .unwrap();
    let v_missing = store
        .snapshot(&"i140-missing-role".into(), &"main".into())
        .unwrap();
    let mut s_missing = store.fork_scratch(v_missing.as_ref()).unwrap();
    let err_missing = planner
        .search_witnesses(
            s_missing.as_mut(),
            &GoalSpec {
                target_expression: "t2:Flag.armed == t2:On".into(),
                horizon: 1.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 2,
                beam_width: 8,
                max_expansions: 32,
            },
        )
        .unwrap_err();
    assert!(
        matches!(&err_missing, SpiError::InvalidSchema(msg) if msg.contains("NoDiscoverableActor")),
        "missing role schema must fail closed with InvalidSchema(NoDiscoverableActor), got {err_missing:?}"
    );
}

#[test]
fn issue140_bifurcation_discovers_custom_actor_without_domain_predicates() {
    let ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix t2: <https://rena.dev/t2/> .

t2:Valve a t2:Actor, t2:SafetyOperator ;
    t2:pressure "0.0"^^xsd:double ;
    t2:armed t2:Ready .
"#;
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "issue140-bifurcation".into(),
        clock: ClockSpec {
            time_unit: "hour".into(),
            integration_dt: 0.5,
            horizon_days: 5.0,
        },
        action_schemas: vec![ActionSchema {
            id: "OpenRelief".into(),
            parameters: vec![ActionParamSpec::new("op", "t2:SafetyOperator")],
            preconditions: vec!["op.armed == t2:Ready".into()],
            effects: vec![GraphEffect::JumpStock {
                target: "op".into(),
                stock: "t2:pressure".into(),
                delta: Some(10.0),
                delta_param: None,
                delta_factor: None,
            }],
            ..ActionSchema::default()
        }],
        ..MechanismBundle::default()
    };

    let store = MemoryWorldStore::new();
    store
        .init_branch_from_turtle("i140-bif", "main", ttl, Some(bundle))
        .unwrap();
    let view = store.snapshot(&"i140-bif".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(view.as_ref()).unwrap();

    let planner = make_planner();
    let tips = planner
        .probe_bifurcations(
            scratch.as_mut(),
            4.0,
            &SearchBudget {
                max_depth: 2,
                beam_width: 8,
                max_expansions: 16,
            },
        )
        .unwrap();
    assert!(
        tips.iter()
            .any(|t| t.intervention_summary.contains("OpenRelief(")),
        "probe_bifurcations must discover custom param op without belongsTo/stationedAt/clue/fatigue, got {tips:?}"
    );
}
