use rena_rdf::term::Term;
use rena_world_api::spi::{
    events_graph_iri, state_graph_iri, ActionArgValue, ActionInvocation, ActionSchema,
    DecisionPolicy, GoalSpec, IntegrationBudget, PlanSearchResult, SearchBudget, SpiError, Truth4,
};
use rena_world_api::{
    anonymize_draft, audit_permutation_invariance, canonical_action_signature,
    compile_isomorphic_draft, extract_l0_outline, load_and_verify_private_mount,
    ChapterCreationSession, IsomorphicBenchmarkDraft, PointwiseCalibratedPolicy, ProgressiveLevel,
    TrajectorySample, UtilityLookaheadPolicy, WorldEngine,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

const NS: &str = "urn:rena:benchmark:jueqinggu:";

fn load_anchor3_draft() -> IsomorphicBenchmarkDraft {
    let raw = include_str!(
        "../../../tests/fixtures/world-benchmarks-v1/jueqinggu-epistemic-v1/isomorphic-counterfactual.json"
    );
    serde_json::from_str(raw).expect("valid jueqinggu fixture")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn term_as_f64(t: &Term) -> f64 {
    match t {
        Term::Literal(l) => l.lexical.parse::<f64>().unwrap(),
        other => panic!("expected numeric literal, got {other:?}"),
    }
}

#[test]
fn anchor3_jueqinggu_progressive_compile_white_lie_and_cf1_counterfactual() {
    let draft = load_anchor3_draft();
    let pkg = compile_isomorphic_draft(&draft, NS).expect("L1/L2 compilation succeeds");
    assert_eq!(pkg.level, ProgressiveLevel::L2ExecutableBundle);

    let engine = WorldEngine::open_rdf_memory();
    let world = "w-jueqinggu".to_string();
    engine
        .init_branch_from_turtle(
            &world,
            "main",
            pkg.turtle.as_bytes(),
            Some(pkg.mechanism_bundle.clone()),
        )
        .unwrap();

    // 1. Epistemic non-interference under white-lie flip of cog:worldTruth.
    let apprentice = format!("{NS}Outcast_Apprentice");
    let strategist = format!("{NS}Wandering_Strategist");
    let savior_claim = format!("{NS}SixteenYear_Savior_Exists");

    let view_app = engine
        .project_actor_view(&world, &"main".into(), &apprentice)
        .unwrap();
    let view_strat = engine
        .project_actor_view(&world, &"main".into(), &strategist)
        .unwrap();
    assert_eq!(
        view_app.claim_truths.get(&savior_claim),
        Some(&Truth4::True)
    );
    assert_eq!(
        view_strat.claim_truths.get(&savior_claim),
        Some(&Truth4::False)
    );

    let flipped_ttl = pkg.turtle.replace(
        "jg:SixteenYear_Savior_Exists a cog:Claim ;\n    cog:worldTruth \"F\" .",
        "jg:SixteenYear_Savior_Exists a cog:Claim ;\n    cog:worldTruth \"T\" .",
    );
    assert_ne!(flipped_ttl, pkg.turtle);
    engine
        .init_branch_from_turtle(
            &world,
            "flipped",
            flipped_ttl.as_bytes(),
            Some(pkg.mechanism_bundle.clone()),
        )
        .unwrap();
    let view_app_flipped = engine
        .project_actor_view(&world, &"flipped".into(), &apprentice)
        .unwrap();
    assert_eq!(view_app.visible_facts, view_app_flipped.visible_facts);
    assert_eq!(view_app.claim_truths, view_app_flipped.claim_truths);

    // Fork CF1 branch before advancing main so CF1 starts at t = 0.0.
    engine
        .fork_branch(&world, &"main".into(), &"cf1".into())
        .unwrap();

    // 2. Baseline continuous crisis time (~15.714d).
    let baseline = engine
        .advance_time(
            &world,
            &"main".into(),
            20.0,
            &IntegrationBudget::default(),
            "base-adv",
        )
        .unwrap();
    let base_crisis = baseline
        .triggered
        .iter()
        .find(|t| t.emit_event == "ToxinFatalCrisis")
        .expect("baseline triggers ToxinFatalCrisis before 20d")
        .crossing_time;
    assert!((base_crisis - 15.7142857).abs() < 0.05);

    // 3. Apply CF1 perturbation: DestroyResource at day 1.0 + SpreadFalseReport at day 1.2.
    let budget = IntegrationBudget::default();
    engine
        .advance_time(&world, &"cf1".into(), 1.0, &budget, "cf1-t1")
        .unwrap();
    engine
        .step_action(
            &world,
            &"cf1".into(),
            &ActionInvocation {
                schema_id: "DestroyCrimsonHerbs".into(),
                actor: format!("{NS}Rival_Wanderer"),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol(format!("{NS}Rival_Wanderer")),
                    ),
                    (
                        "sanctuary".into(),
                        ActionArgValue::Symbol(format!("{NS}Valley_Sanctuary")),
                    ),
                ]),
            },
            &pkg.mechanism_bundle.action_schemas,
            "cf1-destroy-herbs",
        )
        .unwrap();
    engine
        .advance_time(&world, &"cf1".into(), 0.2, &budget, "cf1-t12")
        .unwrap();
    engine
        .step_action(
            &world,
            &"cf1".into(),
            &ActionInvocation {
                schema_id: "SpreadFalseReport".into(),
                actor: format!("{NS}Rival_Wanderer"),
                args: BTreeMap::from([
                    (
                        "sender".into(),
                        ActionArgValue::Symbol(format!("{NS}Rival_Wanderer")),
                    ),
                    ("target".into(), ActionArgValue::Symbol(apprentice.clone())),
                    (
                        "claim".into(),
                        ActionArgValue::Symbol(format!("{NS}Maiden_Isolate_Perished")),
                    ),
                    ("truth".into(), ActionArgValue::Truth(Truth4::True)),
                ]),
            },
            &pkg.mechanism_bundle.action_schemas,
            "cf1-false-report",
        )
        .unwrap();

    // Verify unchecked CF1 hits crisis strictly earlier (~4.886d < 15.714d).
    engine
        .fork_branch(&world, &"cf1".into(), &"cf1-unchecked".into())
        .unwrap();
    let unchecked = engine
        .advance_time(&world, &"cf1-unchecked".into(), 10.0, &budget, "cf1-crisis")
        .unwrap();
    let cf1_crisis = unchecked
        .triggered
        .iter()
        .find(|t| t.emit_event == "ToxinFatalCrisis")
        .expect("CF1 unchecked triggers accelerated ToxinFatalCrisis")
        .crossing_time;
    assert!(cf1_crisis < 6.0 && cf1_crisis < base_crisis);

    // Verify ApplyCrimsonHerb is blocked and planner BottleneckCore cites depleted crimson_herbs.
    let herb_err = engine
        .step_action(
            &world,
            &"cf1".into(),
            &ActionInvocation {
                schema_id: "ApplyCrimsonHerb".into(),
                actor: apprentice.clone(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol(apprentice.clone())),
                    ("host".into(), ActionArgValue::Symbol(apprentice.clone())),
                    (
                        "sanctuary".into(),
                        ActionArgValue::Symbol(format!("{NS}Valley_Sanctuary")),
                    ),
                ]),
            },
            &pkg.mechanism_bundle.action_schemas,
            "cf1-herb-blocked",
        )
        .unwrap_err();
    assert!(matches!(herb_err, SpiError::PreconditionFailed(_)));

    let search_budget = SearchBudget {
        max_depth: 3,
        beam_width: 16,
        max_expansions: 256,
    };
    let herb_plan = engine
        .search_witnesses(
            &world,
            &"cf1".into(),
            &GoalSpec {
                target_expression: "jg:Outcast_Apprentice.herb_relief_score >= 1.0".into(),
                horizon: 10.0,
                ..GoalSpec::default()
            },
            &search_budget,
        )
        .unwrap();
    match herb_plan {
        PlanSearchResult::Unreachable(core) => {
            assert!(
                core.reason.contains("crimson_herbs"),
                "unexpected bottleneck core: {}",
                core.reason
            );
        }
        other => panic!("expected Unreachable(BottleneckCore), got {other:?}"),
    }

    // 4. Survival path via AdministerAntidotePill and SPARQL verification.
    let survival = engine
        .search_witnesses(
            &world,
            &"cf1".into(),
            &GoalSpec {
                target_expression: "jg:Outcast_Apprentice.toxicity <= 70.0".into(),
                horizon: 10.0,
                ..GoalSpec::default()
            },
            &search_budget,
        )
        .unwrap();
    assert!(
        matches!(survival, PlanSearchResult::FeasibleWitnesses(ref ws) if ws.iter().any(|w| w.iter().any(|a| a.starts_with("AdministerAntidotePill")))),
        "expected survival witness using AdministerAntidotePill, got {survival:?}"
    );

    engine
        .step_action(
            &world,
            &"cf1".into(),
            &ActionInvocation {
                schema_id: "AdministerAntidotePill".into(),
                actor: apprentice.clone(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol(apprentice.clone())),
                    ("host".into(), ActionArgValue::Symbol(apprentice.clone())),
                    (
                        "sanctuary".into(),
                        ActionArgValue::Symbol(format!("{NS}Valley_Sanctuary")),
                    ),
                ]),
            },
            &pkg.mechanism_bundle.action_schemas,
            "cf1-antidote",
        )
        .unwrap();
    let survived = engine
        .advance_time(&world, &"cf1".into(), 10.0, &budget, "cf1-survive-10d")
        .unwrap();
    assert!(survived
        .triggered
        .iter()
        .all(|t| t.emit_event != "ToxinFatalCrisis"));

    let state_g = state_graph_iri(&world, "cf1");
    let rows = engine
        .query_sparql(&format!(
            "PREFIX jg: <{NS}> SELECT ?tox ?herbs WHERE {{ GRAPH <{state_g}> {{ jg:Outcast_Apprentice jg:toxicity ?tox . jg:Valley_Sanctuary jg:crimson_herbs ?herbs . }} }}"
        ))
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(term_as_f64(&rows[0]["tox"]) < 40.0);
    assert!(term_as_f64(&rows[0]["herbs"]).abs() < 1e-9);

    // 5. Private mount verification and anonymized draft causal isomorphism.
    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mdir = std::env::temp_dir().join(format!("rena-m3-e2e-mount-{uniq}"));
    fs::create_dir_all(mdir.join("slices")).unwrap();
    let slice_txt = b"Valley_Lord withheld herb access while Outcast_Apprentice suffered.";
    fs::write(mdir.join("slices/valley.txt"), slice_txt).unwrap();
    let mjson = serde_json::json!({
        "contract": "rena-private-corpus-mount/1",
        "work_id": "anchor3-e2e",
        "mount_env_var": "RENA_PRIVATE_BENCHMARK_CORPUS_DIR",
        "chapters": [{
            "id": "s1",
            "title": "Valley Slice",
            "relative_txt_path": "slices/valley.txt",
            "sha256": sha256_hex(slice_txt)
        }],
        "expected_entities": ["Valley_Lord", "Outcast_Apprentice"]
    })
    .to_string();
    let verified = load_and_verify_private_mount(&mjson, &mdir).unwrap();
    let l0 = extract_l0_outline(&verified);
    assert_eq!(l0.covered_entities.len(), 2);
    let _ = fs::remove_dir_all(&mdir);

    let (anon, _) = anonymize_draft(&draft, "Anon");
    let anon_pkg = compile_isomorphic_draft(&anon, "urn:rena:benchmark:anon:").unwrap();
    let anon_engine = WorldEngine::open_memory();
    anon_engine
        .init_branch_from_turtle(
            "w-anon",
            "main",
            anon_pkg.turtle.as_bytes(),
            Some(anon_pkg.mechanism_bundle),
        )
        .unwrap();
    let anon_adv = anon_engine
        .advance_time(&"w-anon".into(), &"main".into(), 20.0, &budget, "anon-base")
        .unwrap();
    let anon_crisis = anon_adv
        .triggered
        .iter()
        .find(|t| t.emit_event == "ToxinFatalCrisis")
        .unwrap()
        .crossing_time;
    assert!((anon_crisis - base_crisis).abs() < 1e-6);
}

#[test]
fn m3_multi_turn_episode_loop_and_pointwise_distillation() {
    let draft = load_anchor3_draft();
    let world = "w-episode-3turn".to_string();
    let mut session = ChapterCreationSession::bootstrap_from_draft(
        WorldEngine::open_rdf_memory(),
        &world,
        "main",
        &draft,
        NS,
    )
    .unwrap();

    // Chapter 1: Botanist_Monk discloses real CrimsonHerb cure truth -> WaitAndObserve 1.0d.
    let rep1 = session
        .rehearse_chapter(
            "Outcast_Apprentice",
            5.0,
            &UtilityLookaheadPolicy::default(),
            None,
        )
        .unwrap();
    assert!(!rep1.grounded_actions.is_empty());

    let ch1 = session
        .commit_chapter_turn(
            "ch01",
            ActionInvocation {
                schema_id: "WaitAndObserve".into(),
                actor: session.resolve_iri("Outcast_Apprentice"),
                args: BTreeMap::from([(
                    "actor".into(),
                    ActionArgValue::Symbol(session.resolve_iri("Outcast_Apprentice")),
                )]),
            },
            1.0,
        )
        .unwrap();
    assert!((ch1.current_time - 1.0).abs() < 1e-9);

    // Honest Chapter 1 audit passes; leaking secret or white-lie fails.
    let clean_audit = session
        .audit_chapter_draft(
            "Outcast_Apprentice",
            &[],
            &[],
            &[("Outcast_Apprentice", "toxicity", 45.0, 52.0)],
        )
        .unwrap();
    assert!(clean_audit.consistent);
    let leak_audit = session
        .audit_chapter_draft(
            "Outcast_Apprentice",
            &[],
            &[
                "Matriarch_Captive_Alive_In_Pit",
                "SixteenYear_Savior_Exists",
            ],
            &[],
        )
        .unwrap();
    assert!(!leak_audit.consistent);
    assert_eq!(leak_audit.epistemic_violations.len(), 2);

    // Chapter 2: Rival_Wanderer burns crimson herbs & spreads grief report, +0.2d.
    let _ch2_burn = session
        .commit_chapter_turn(
            "ch02a",
            ActionInvocation {
                schema_id: "DestroyCrimsonHerbs".into(),
                actor: session.resolve_iri("Rival_Wanderer"),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Rival_Wanderer")),
                    ),
                    (
                        "sanctuary".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Valley_Sanctuary")),
                    ),
                ]),
            },
            0.0,
        )
        .unwrap();
    let _ch2_rumor = session
        .commit_chapter_turn(
            "ch02b",
            ActionInvocation {
                schema_id: "SpreadFalseReport".into(),
                actor: session.resolve_iri("Rival_Wanderer"),
                args: BTreeMap::from([
                    (
                        "sender".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Rival_Wanderer")),
                    ),
                    (
                        "target".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Outcast_Apprentice")),
                    ),
                    (
                        "claim".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Maiden_Isolate_Perished")),
                    ),
                    ("truth".into(), ActionArgValue::Truth(Truth4::True)),
                ]),
            },
            0.2,
        )
        .unwrap();

    // Draft claiming depleted crimson_herbs fails resource audit.
    let hallucinated_herb = session
        .audit_chapter_draft(
            "Outcast_Apprentice",
            &[("Valley_Sanctuary", "crimson_herbs", 1.0)],
            &[],
            &[],
        )
        .unwrap();
    assert!(!hallucinated_herb.consistent);
    assert_eq!(hallucinated_herb.resource_violations.len(), 1);

    // Chapter 3: Pointwise trajectory distillation from rehearsal, then AdministerAntidotePill + 5.0d.
    let rep3 = session
        .rehearse_chapter(
            "Outcast_Apprentice",
            10.0,
            &UtilityLookaheadPolicy::default(),
            Some(&GoalSpec {
                target_expression: "jg:Outcast_Apprentice.toxicity <= 70.0".into(),
                horizon: 10.0,
                ..GoalSpec::default()
            }),
        )
        .unwrap();
    let cure_idx = rep3
        .grounded_actions
        .iter()
        .position(|a| {
            a.schema_id == "AdministerAntidotePill"
                && a.args.get("host").and_then(|v| v.as_symbol())
                    == Some(session.resolve_iri("Outcast_Apprentice").as_str())
        })
        .expect("antidote cure candidate available");
    let cure_sig = canonical_action_signature(&rep3.grounded_actions[cure_idx]).unwrap();
    let sample = TrajectorySample {
        actor_view: rep3.actor_view.clone(),
        grounded: rep3.grounded_actions.clone(),
        lookahead: rep3.previews.clone(),
        chosen_canonical_sig: cure_sig.clone(),
    };
    let mut pw =
        PointwiseCalibratedPolicy::fit_from_trajectories(std::slice::from_ref(&sample), 80, 0.35)
            .unwrap();
    let (ece_before, ece_after) = pw.calibrate_temperature(&[sample]).unwrap();
    assert!(ece_after <= ece_before + 1e-12);

    // Audit permutation invariance on all cyclic rotations of grounded actions.
    let n = rep3.grounded_actions.len();
    let perms: Vec<Vec<usize>> = (0..n)
        .map(|k| (0..n).map(|i| (i + k) % n).collect())
        .collect();
    let (pw_sig, checked) = audit_permutation_invariance(
        &pw,
        &rep3.actor_view,
        &rep3.grounded_actions,
        &rep3.previews,
        &perms,
    )
    .unwrap();
    assert_eq!(checked, n);
    assert_eq!(pw_sig, cure_sig);

    let chosen = &rep3.grounded_actions[pw
        .select(&rep3.actor_view, &rep3.grounded_actions, &rep3.previews)
        .unwrap()
        .chosen_index];
    let _ch3_disclose = session
        .commit_chapter_turn(
            "ch03a",
            ActionInvocation {
                schema_id: "DiscloseTruth".into(),
                actor: session.resolve_iri("Botanist_Monk"),
                args: BTreeMap::from([
                    (
                        "sender".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Botanist_Monk")),
                    ),
                    (
                        "holder".into(),
                        ActionArgValue::Symbol(session.resolve_iri("Outcast_Apprentice")),
                    ),
                    (
                        "claim".into(),
                        ActionArgValue::Symbol(session.resolve_iri("CrimsonHerb_Cures_Toxin")),
                    ),
                    ("truth".into(), ActionArgValue::Truth(Truth4::True)),
                ]),
            },
            0.0,
        )
        .unwrap();
    let ch3 = session
        .commit_chapter_turn(
            "ch03b",
            ActionInvocation {
                schema_id: chosen.schema_id.clone(),
                actor: session.resolve_iri("Outcast_Apprentice"),
                args: chosen.args.clone(),
            },
            5.0,
        )
        .unwrap();
    assert!(ch3
        .triggered_events
        .iter()
        .all(|(e, _)| e != "ToxinFatalCrisis"));

    let final_audit = session
        .audit_chapter_draft(
            "Outcast_Apprentice",
            &[],
            &["CrimsonHerb_Cures_Toxin"],
            &[
                ("Outcast_Apprentice", "toxicity", 0.0, 25.0),
                ("Valley_Sanctuary", "antidote_pills", 0.0, 0.0),
            ],
        )
        .unwrap();
    assert!(
        final_audit.consistent,
        "unexpected audit diff: {final_audit:?}"
    );

    // Read back 3-chapter causal event graph via native SPARQL.
    let ev_g = events_graph_iri(&world, "main");
    let rows = session
        .engine
        .query_sparql(&format!(
            "SELECT ?kind WHERE {{ GRAPH <{ev_g}> {{ ?ev a <urn:rena:world-vocab:CommittedEvent> ; <urn:rena:world-vocab:eventKind> ?kind . }} }}"
        ))
        .unwrap();
    let _schemas: &[ActionSchema] = &session.schemas;
    assert!(
        rows.len() >= 5,
        "expected at least 5 committed chapter action events, got {}",
        rows.len()
    );
}
