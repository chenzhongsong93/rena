use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_planner::{
    evaluate_goal, evaluate_goal_tristate, evaluate_goal_tristate_with_quads, BeamHybridPlanner,
    GoalTriState, MultiActorTurnSpec, TurnActionOption, TurnActorSpec, TurnSearchOutcome,
};
use rena_world_spi::{
    ActionArgValue, ActionParamSpec, ActionSchema, ClockSpec, EventVisibility, GoalSpec,
    GraphEffect, HybridPlanner, MechanismBundle, PlanSearchResult, SearchBudget, WorldStore,
};
use rena_world_store_mem::MemoryWorldStore;
use std::collections::BTreeMap;
use std::sync::Arc;

fn make_planner() -> BeamHybridPlanner {
    BeamHybridPlanner::new(
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    )
}

fn build_branching_world_and_bundle(
    branch_factor: usize,
    with_dead_end_tag: bool,
) -> (Vec<u8>, MechanismBundle) {
    let mut ttl = String::from(
        "@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
         @prefix t14: <https://rena.dev/t14/> .\n\
         t14:Agent a t14:Actor ;\n\
             t14:progress \"0.0\"^^xsd:double ;\n\
             t14:lane t14:Start .\n",
    );
    if with_dead_end_tag {
        ttl.push_str("t14:Agent t14:locked \"0.0\"^^xsd:double .\n");
    }

    let mut schemas = Vec::new();
    for idx in 0..branch_factor {
        let lane_iri = format!("t14:Lane{idx}");
        let mut preconditions = Vec::new();
        let mut effects = vec![
            GraphEffect::SetProperty {
                target: "a".into(),
                predicate: "t14:lane".into(),
                value: lane_iri,
            },
            GraphEffect::JumpStock {
                target: "a".into(),
                stock: "t14:progress".into(),
                delta: Some(1.0),
                delta_param: None,
                delta_factor: None,
            },
        ];
        if with_dead_end_tag && idx == 0 {
            // Surviving low-score branch immediately locks after 1 move so beam empties later.
            preconditions.push("a.locked == 0".into());
            effects.push(GraphEffect::SetScalar {
                target: "a".into(),
                stock: "t14:locked".into(),
                value: 1.0,
            });
        } else if with_dead_end_tag {
            preconditions.push("a.locked == 999".into());
        }
        schemas.push(ActionSchema {
            id: format!("Step_{idx}"),
            parameters: vec![ActionParamSpec::new("a", "t14:Actor").with_actor(true)],
            preconditions,
            effects,
            visibility: EventVisibility::PublicByExposure,
        });
    }

    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "t14-pruning-benchmark".into(),
        clock: ClockSpec::default(),
        action_schemas: schemas,
        ..MechanismBundle::default()
    };
    (ttl.into_bytes(), bundle)
}

#[test]
fn t14_100_pruning_and_depth_cutoff_cases_never_report_unreachable() {
    let planner = make_planner();
    let store = MemoryWorldStore::new();

    // 1. 40 search_witnesses depth-cutoff cases (frontier non-empty at max_depth, expansions < max_expansions)
    for case_idx in 0..40usize {
        let max_depth = 1 + (case_idx % 3);
        let branch_factor = 2 + (case_idx % 3);
        let (ttl, bundle) = build_branching_world_and_bundle(branch_factor, false);
        let wid = format!("t14-sw-depth-{case_idx}");
        store
            .init_branch_from_turtle(&wid, "main", &ttl, Some(bundle))
            .unwrap();
        let branch_id = "main".to_string();
        let view = store.snapshot(&wid, &branch_id).unwrap();
        let mut scratch = store.fork_scratch(view.as_ref()).unwrap();
        let res = planner
            .search_witnesses(
                scratch.as_mut(),
                &GoalSpec {
                    target_expression: "t14:Agent.progress >= 25.0".into(),
                    horizon: 0.0,
                    ..GoalSpec::default()
                },
                &SearchBudget {
                    max_depth,
                    beam_width: 16,
                    max_expansions: 50_000,
                },
            )
            .unwrap();
        assert!(
            matches!(res, PlanSearchResult::BudgetExhausted),
            "sw-depth-{case_idx} with expansions << max_expansions must return BudgetExhausted, got {res:?}"
        );
    }

    // 2. 20 search_witnesses beam_width-pruning cases (next.len() > beam_width drops nodes)
    for case_idx in 0..20usize {
        let dead_end_after_prune = case_idx % 2 == 1;
        let branch_factor = 4 + (case_idx % 3);
        let ttl_bundle = if dead_end_after_prune {
            // Multiple actions generate 3 distinct states at depth 0, beam_width=1 keeps only 1;
            // construct 3 unconditional schemas that lock at depth 1 so depth 1 empties cleanly.
            let mut schemas = Vec::new();
            for idx in 0..branch_factor {
                schemas.push(ActionSchema {
                    id: format!("Lock_{idx}"),
                    parameters: vec![ActionParamSpec::new("a", "t14:Actor").with_actor(true)],
                    preconditions: vec!["a.progress <= 0.5".into()],
                    effects: vec![
                        GraphEffect::SetProperty {
                            target: "a".into(),
                            predicate: "t14:lane".into(),
                            value: format!("t14:Branch{idx}"),
                        },
                        GraphEffect::JumpStock {
                            target: "a".into(),
                            stock: "t14:progress".into(),
                            delta: Some(1.0),
                            delta_param: None,
                            delta_factor: None,
                        },
                    ],
                    visibility: EventVisibility::PublicByExposure,
                });
            }
            let ttl = b"@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                        @prefix t14: <https://rena.dev/t14/> .\n\
                        t14:Agent a t14:Actor ; t14:progress \"0.0\"^^xsd:double ; t14:lane t14:S .\n"
                .to_vec();
            let bundle = MechanismBundle {
                contract: "rena-world-mechanisms/1".into(),
                benchmark_id: "t14-beam-deadend".into(),
                clock: ClockSpec::default(),
                action_schemas: schemas,
                ..MechanismBundle::default()
            };
            (ttl, bundle)
        } else {
            build_branching_world_and_bundle(branch_factor, false)
        };
        let wid = format!("t14-sw-beam-{case_idx}");
        store
            .init_branch_from_turtle(&wid, "main", &ttl_bundle.0, Some(ttl_bundle.1))
            .unwrap();
        let branch_id = "main".to_string();
        let view = store.snapshot(&wid, &branch_id).unwrap();
        let mut scratch = store.fork_scratch(view.as_ref()).unwrap();
        let res = planner
            .search_witnesses(
                scratch.as_mut(),
                &GoalSpec {
                    target_expression: "t14:Agent.progress >= 25.0".into(),
                    horizon: 0.0,
                    ..GoalSpec::default()
                },
                &SearchBudget {
                    max_depth: 3 + (case_idx % 2),
                    beam_width: 1 + (case_idx % 2),
                    max_expansions: 50_000,
                },
            )
            .unwrap();
        assert!(
            matches!(res, PlanSearchResult::BudgetExhausted),
            "sw-beam-{case_idx} with beam pruning must return BudgetExhausted, got {res:?}"
        );
    }

    // 3. 40 search_multi_actor_turns depth-cutoff & beam-pruning cases (2 actors per MultiActorTurnSpec)
    for case_idx in 0..40usize {
        let is_beam_prune = case_idx >= 20;
        let branch_factor = if is_beam_prune { 3 } else { 2 };
        let (mut ttl_bytes, bundle) = build_branching_world_and_bundle(branch_factor, false);
        ttl_bytes.extend_from_slice(
            b"t14:AgentB a t14:Actor ; t14:progress \"0.0\"^^xsd:double ; t14:lane t14:Start .\n",
        );
        let args_a = BTreeMap::from([(
            "a".to_string(),
            ActionArgValue::Symbol("https://rena.dev/t14/Agent".into()),
        )]);
        let args_b = BTreeMap::from([(
            "a".to_string(),
            ActionArgValue::Symbol("https://rena.dev/t14/AgentB".into()),
        )]);
        let options_a: Vec<TurnActionOption> = (0..branch_factor)
            .map(|idx| TurnActionOption {
                label: format!("opt_a_{idx}"),
                schema_id: format!("Step_{idx}"),
                args: args_a.clone(),
            })
            .collect();
        let options_b: Vec<TurnActionOption> = (0..branch_factor)
            .map(|idx| TurnActionOption {
                label: format!("opt_b_{idx}"),
                schema_id: format!("Step_{idx}"),
                args: args_b.clone(),
            })
            .collect();
        let spec = MultiActorTurnSpec {
            actors: vec![
                TurnActorSpec {
                    actor_iri: "https://rena.dev/t14/Agent".into(),
                    options: options_a,
                },
                TurnActorSpec {
                    actor_iri: "https://rena.dev/t14/AgentB".into(),
                    options: options_b,
                },
            ],
            exclusive_schemas: vec![],
            phase_unlock_stock: None,
            guard_focus_pre_unlock: vec![],
            guard_focus_post_unlock: vec![],
            secondary_cost_props: vec![],
            tertiary_alarm_key: None,
            goal_expr: "t14:Agent.progress >= 25.0".into(),
            step_duration: 0.0,
            max_turns: if is_beam_prune { 2 } else { 1 + (case_idx % 2) },
            max_solutions: 4,
        };
        let wid = format!("t14-mt-{case_idx}");
        store
            .init_branch_from_turtle(&wid, "main", &ttl_bytes, Some(bundle))
            .unwrap();
        let branch_id = "main".to_string();
        let view = store.snapshot(&wid, &branch_id).unwrap();
        let scratch = store.fork_scratch(view.as_ref()).unwrap();
        let outcome = planner
            .search_multi_actor_turns(
                scratch.as_ref(),
                &spec,
                &SearchBudget {
                    max_depth: 6,
                    beam_width: if is_beam_prune { 2 } else { 16 },
                    max_expansions: 50_000,
                },
            )
            .unwrap();
        assert!(
            matches!(outcome, TurnSearchOutcome::BudgetExhausted(_)),
            "mt-{case_idx} must return TurnSearchOutcome::BudgetExhausted, got {outcome:?}"
        );
    }
}

#[test]
fn t14_100_open_world_missing_attributes_return_unsupported_never_contradicts_or_zero_ok() {
    let store = MemoryWorldStore::new();
    let ttl = b"@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                @prefix t14: <https://rena.dev/t14/> .\n\
                t14:Entity a t14:Thing .\n\
                t14:ActorA a t14:Actor .\n\
                t14:Present a t14:Thing ; t14:level \"5.0\"^^xsd:double ; t14:mode t14:Ready .\n";
    store
        .init_branch_from_turtle("t14-open", "main", ttl, None)
        .unwrap();
    let wid = "t14-open".to_string();
    let bid = "main".to_string();
    let view = store.snapshot(&wid, &bid).unwrap();

    let patterns = [
        "<= 5.0",
        "== 0.0",
        ">= 1.0",
        "< 10.0",
        "!= 0.0",
        "> 0.0",
        "== t14:Closed",
        "!= t14:Closed",
    ];
    for idx in 0..100usize {
        let expr = if idx >= 88 {
            format!("claim(t14:ActorA, t14:UnobservedClaim{idx}) == True")
        } else if idx >= 80 {
            format!("claim(t14:ActorA, t14:UnobservedClaim{idx}) != False")
        } else {
            let pat = patterns[idx % patterns.len()];
            format!("t14:Entity.missingAttr{idx} {pat}")
        };

        let (state, deficit) = evaluate_goal_tristate(view.as_ref(), &expr).unwrap();
        assert_eq!(
            state,
            GoalTriState::Unsupported,
            "case #{idx} '{expr}' must be Unsupported, got {state:?} (deficit={deficit})"
        );
        assert!(
            deficit > 0.0,
            "case #{idx} '{expr}' Unsupported must have positive deficit, got {deficit}"
        );
        let (ok, bool_def) = evaluate_goal(view.as_ref(), &expr).unwrap();
        assert!(
            !ok && bool_def > 0.0,
            "case #{idx} '{expr}' evaluate_goal must return false (got ok={ok}, def={bool_def})"
        );
    }
}

#[test]
fn t14_tristate_conjunction_precedence_and_positive_ok_contradicts() {
    let store = MemoryWorldStore::new();
    let ttl = b"@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                @prefix t14: <https://rena.dev/t14/> .\n\
                t14:Subject a t14:Thing ;\n\
                    t14:hp \"10.0\"^^xsd:double ;\n\
                    t14:state t14:Alive .\n";
    store
        .init_branch_from_turtle("t14-conj", "main", ttl, None)
        .unwrap();
    let wid = "t14-conj".to_string();
    let bid = "main".to_string();
    let view = store.snapshot(&wid, &bid).unwrap();
    let quads = view.state_quads();

    // Ok && Ok => Ok
    let (st, def) = evaluate_goal_tristate(
        view.as_ref(),
        "t14:Subject.hp >= 5.0 && t14:Subject.state == t14:Alive",
    )
    .unwrap();
    assert_eq!(st, GoalTriState::Ok);
    assert_eq!(def, 0.0);

    // Ok && Unsupported => Unsupported
    let (st, _) = evaluate_goal_tristate_with_quads(
        view.prefixes(),
        &quads,
        "t14:Subject.hp >= 5.0 && t14:Subject.shield <= 3.0",
    )
    .unwrap();
    assert_eq!(st, GoalTriState::Unsupported);

    // Unsupported && Contradicts => Contradicts
    let (st, _) = evaluate_goal_tristate(
        view.as_ref(),
        "t14:Subject.shield <= 3.0 && t14:Subject.state != t14:Alive",
    )
    .unwrap();
    assert_eq!(st, GoalTriState::Contradicts);

    // Contradicts && Ok => Contradicts
    let (st, _) = evaluate_goal_tristate_with_quads(
        view.prefixes(),
        &quads,
        "t14:Subject.hp <= 2.0 && t14:Subject.state == t14:Alive",
    )
    .unwrap();
    assert_eq!(st, GoalTriState::Contradicts);
}
