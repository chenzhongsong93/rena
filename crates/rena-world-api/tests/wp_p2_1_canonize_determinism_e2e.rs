use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_api::spi::{
    ActionArgValue, ActionInvocation, BranchId, CanonizeOptions, CanonizeStrategy,
    IntegrationBudget, MechanismBundle, SpiError, SpiResult, StepReceiptMeta, Truth4,
    TurnBarrierHook, WorldDelta, WorldId, WorldView, XSD_DOUBLE,
};
use rena_world_api::WorldEngine;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn guandu_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/world-benchmarks-v1/guandu-supply-v1")
}

fn load_guandu() -> (Vec<u8>, MechanismBundle) {
    let dir = guandu_dir();
    let ttl = std::fs::read(dir.join("world.ttl")).unwrap();
    let mech: MechanismBundle =
        serde_json::from_str(&std::fs::read_to_string(dir.join("mechanisms.json")).unwrap())
            .unwrap();
    (ttl, mech)
}

fn nonlinear_det_bundle() -> MechanismBundle {
    serde_json::from_value(json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "wp-p2-1-det-math-v1",
        "dimensions": {
            "base": ["water", "day"],
            "conversions": []
        },
        "clock": { "time_unit": "day", "integration_dt": 0.125, "horizon_days": 5.0 },
        "flow_templates": [
            {
                "id": "NonlinearDecay",
                "description": "Deterministic exp/ln/pow continuous flow",
                "match": { "entity_type": "ex:Reservoir" },
                "rate_expression": "(pow(res.level / 100.0[water] + 1.0, 0.5) * exp(-0.1[1/day] * 1.0[day]) + ln(res.level / 100.0[water] + 2.0)) * 5.0[water/day]",
                "rate_unit": "water/day",
                "outflow": { "target": "res", "stock": "ex:level" }
            }
        ],
        "threshold_rules": [],
        "action_schemas": [
            {
                "id": "OpenSpillway",
                "parameters": [
                    { "name": "actor", "type": "ex:Operator" },
                    { "name": "gate", "type": "ex:Gate" }
                ],
                "preconditions": [
                    "gate.status == ex:Armed"
                ],
                "effects": [
                    { "op": "set_property", "target": "gate", "predicate": "ex:status", "value": "ex:Released" },
                    { "op": "jump_stock", "target": "gate", "stock": "ex:cycles", "delta": 1.0 }
                ]
            }
        ]
    }))
    .unwrap()
}

fn det_seed_ttl() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:det:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:alice rdf:type ex:Operator .
ex:pool rdf:type ex:Reservoir ; ex:level "120.0"^^xsd:double .
ex:gate1 rdf:type ex:Gate ; ex:status ex:Armed ; ex:cycles "2.0"^^xsd:double .
"#
}

struct RejectAllBarrier {
    hits: Arc<AtomicUsize>,
}

impl TurnBarrierHook for RejectAllBarrier {
    fn before_replay_intent(
        &self,
        _world: &WorldId,
        _target_branch: &BranchId,
        intent: &rena_world_api::spi::IntentRecord,
        _view: &dyn WorldView,
    ) -> SpiResult<()> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Err(SpiError::PolicyError(format!(
            "barrier denied seq {}",
            intent.seq
        )))
    }
}

#[test]
fn canonize_fast_forward_and_dual_store_provo_and_revert() {
    let (ttl, mech) = load_guandu();

    for use_rdf in [false, true] {
        let engine = if use_rdf {
            WorldEngine::open_rdf_memory()
        } else {
            WorldEngine::open_memory()
        };
        let world = "guandu".to_string();
        let main_b = "main".to_string();
        let feat_b = "feat".to_string();

        let h0 = engine
            .init_branch_from_turtle(&world, &main_b, &ttl, Some(mech.clone()))
            .unwrap();
        let _fh0 = engine.fork_branch(&world, &main_b, &feat_b).unwrap();

        let inv = ActionInvocation {
            schema_id: "DeliverIntel".into(),
            actor: "gd:XuYou".into(),
            args: [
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
            ]
            .into_iter()
            .collect(),
        };
        let _ = engine
            .step_action(&world, &feat_b, &inv, &mech.action_schemas, "ff-step")
            .unwrap();
        let adv = engine
            .advance_time(
                &world,
                &feat_b,
                1.5,
                &IntegrationBudget::default(),
                "ff-adv",
            )
            .unwrap();

        let merged = engine
            .canonize_branch(
                &world,
                &feat_b,
                &main_b,
                &CanonizeOptions {
                    operation_id: "ff-merge".into(),
                    actor: Some("gd:CaoCao".into()),
                    anchored_at: Some("2026-12-04T02:00:00Z".into()),
                    allow_commutative_fast_rebase: true,
                    ..CanonizeOptions::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(merged.strategy, CanonizeStrategy::FastForward);
        assert_eq!(merged.replayed_intents, 2);
        assert_eq!(merged.source_head, adv.final_head);

        let main_snap = engine.snapshot(&world, &main_b).unwrap();
        assert!((main_snap.current_time() - 1.5).abs() < 1e-9);
        assert!(!main_snap.cognition_for(&"gd:CaoCao".into()).is_empty());

        if use_rdf {
            let rows = engine
                .query_sparql_in_branch(
                    &world,
                    &main_b,
                    "PREFIX prov: <http://www.w3.org/ns/prov#>
                     SELECT ?parent WHERE {
                       GRAPH <urn:rena:world:guandu:branch:main:events> { ?s prov:wasDerivedFrom ?parent }
                     }",
                )
                .unwrap();
            let parents: Vec<String> = rows
                .into_iter()
                .filter_map(|m| match m.get("parent") {
                    Some(Term::NamedNode(n)) => Some(n.0.clone()),
                    _ => None,
                })
                .collect();
            assert!(parents.iter().any(|p| p.contains(":branch:feat:snapshot:")));
            assert!(parents.iter().any(|p| p.contains(":branch:main:snapshot:")));
        }

        let rev = engine
            .revert_commit(
                &world,
                &main_b,
                merged.exec_id.as_deref().unwrap(),
                Some("gd:CaoCao"),
                Some("2026-12-04T02:01:00Z"),
            )
            .unwrap();
        assert_eq!(rev.restored_head, h0);
        assert_eq!(engine.snapshot(&world, &main_b).unwrap().head_digest(), &h0);
    }
}

#[test]
fn canonize_commutative_fast_rebase_and_overlap_fallback() {
    let engine = WorldEngine::open_rdf_memory();
    let world = "comm".to_string();
    let main_b = "main".to_string();
    let feat_b = "feat".to_string();
    let overlap_b = "overlap".to_string();

    let ttl = br#"
@prefix ex: <urn:test:c:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:alice ex:hp "100.0"^^xsd:double .
ex:bob ex:hp "100.0"^^xsd:double .
"#;
    let h0 = engine
        .init_branch_from_turtle(&world, &main_b, ttl, None)
        .unwrap();
    let fh0 = engine.fork_branch(&world, &main_b, &feat_b).unwrap();
    let oh0 = engine.fork_branch(&world, &main_b, &overlap_b).unwrap();

    let s_alice = Term::NamedNode(NamedNode::new("urn:test:c:alice"));
    let s_bob = Term::NamedNode(NamedNode::new("urn:test:c:bob"));
    let p_hp = NamedNode::new("urn:test:c:hp");
    let lit = |v: &str| {
        Term::Literal(Literal {
            lexical: v.into(),
            datatype: Some(NamedNode::new(XSD_DOUBLE)),
            lang: None,
            dir: None,
        })
    };

    // Disjoint edit on main (bob) and feat (alice).
    let m_main = engine
        .commit_delta(
            &h0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: main_b.clone(),
                quad_deletes: vec![Quad::triple(s_bob.clone(), p_hp.clone(), lit("100.0"))],
                quad_inserts: vec![Quad::triple(s_bob.clone(), p_hp.clone(), lit("85.0"))],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "m-bob".into(),
                actor: None,
                cause: "mutate:bob".into(),
            },
        )
        .unwrap();
    let _ = engine
        .commit_delta(
            &fh0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: feat_b.clone(),
                quad_deletes: vec![Quad::triple(s_alice.clone(), p_hp.clone(), lit("100.0"))],
                quad_inserts: vec![Quad::triple(s_alice.clone(), p_hp.clone(), lit("60.0"))],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "f-alice".into(),
                actor: None,
                cause: "mutate:alice".into(),
            },
        )
        .unwrap();

    let fast = engine
        .canonize_branch(
            &world,
            &feat_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "merge-comm".into(),
                allow_commutative_fast_rebase: true,
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(fast.strategy, CanonizeStrategy::CommutativeFastRebase);
    let snap = engine.snapshot(&world, &main_b).unwrap();
    assert!(snap
        .object_values("urn:test:c:alice", "urn:test:c:hp")
        .contains(&lit("60.0")));
    assert!(snap
        .object_values("urn:test:c:bob", "urn:test:c:hp")
        .contains(&lit("85.0")));

    // Overlapping edit on `overlap` touching `bob` falls back from CommutativeFastRebase to Resimulated.
    let _ = engine
        .commit_delta(
            &oh0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: overlap_b.clone(),
                quad_deletes: vec![Quad::triple(s_bob.clone(), p_hp.clone(), lit("100.0"))],
                quad_inserts: vec![Quad::triple(s_bob, p_hp, lit("120.0"))],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "o-bob".into(),
                actor: None,
                cause: "mutate:bob_over".into(),
            },
        )
        .unwrap();
    let resim = engine
        .canonize_branch(
            &world,
            &overlap_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "merge-over".into(),
                allow_commutative_fast_rebase: true,
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(resim.strategy, CanonizeStrategy::Resimulated);
    let _ = m_main;
}

#[test]
fn canonize_resimulated_ode_action_barrier_and_precondition_409() {
    let bundle = nonlinear_det_bundle();
    let engine = WorldEngine::open_rdf_memory();
    let world = "wresim".to_string();
    let main_b = "main".to_string();
    let feat_b = "feat".to_string();
    let broken_b = "broken".to_string();

    let h0 = engine
        .init_branch_from_turtle(&world, &main_b, det_seed_ttl(), Some(bundle.clone()))
        .unwrap();
    let _fh0 = engine.fork_branch(&world, &main_b, &feat_b).unwrap();
    let bh0 = engine.fork_branch(&world, &main_b, &broken_b).unwrap();

    let inv = ActionInvocation {
        schema_id: "OpenSpillway".into(),
        actor: "ex:alice".into(),
        args: [
            ("actor".into(), ActionArgValue::Symbol("ex:alice".into())),
            ("gate".into(), ActionArgValue::Symbol("ex:gate1".into())),
        ]
        .into_iter()
        .collect(),
    };

    // Fork `feat`: open spillway + integrate nonlinear ODE for 1.5 days.
    let _ = engine
        .step_action(&world, &feat_b, &inv, &bundle.action_schemas, "open-1")
        .unwrap();
    let _ = engine
        .advance_time(&world, &feat_b, 1.5, &IntegrationBudget::default(), "adv-1")
        .unwrap();

    // Also record same action on `broken`.
    let _ = engine
        .step_action(&world, &broken_b, &inv, &bundle.action_schemas, "open-2")
        .unwrap();
    let _ = bh0;

    // Diverge `main` cleanly with unrelated marker so target moves off fork_base_head.
    let diverged = engine
        .commit_delta(
            &h0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: main_b.clone(),
                quad_inserts: vec![Quad::triple(
                    Term::NamedNode(NamedNode::new("urn:test:det:log")),
                    NamedNode::new("urn:test:det:note"),
                    Term::Literal(Literal {
                        lexical: "diverged".into(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                )],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "main-note".into(),
                actor: None,
                cause: "mutate:note".into(),
            },
        )
        .unwrap();

    // 1. TurnBarrierHook rejection returns RebasePreconditionBroken and leaves target untouched.
    let barrier_hits = Arc::new(AtomicUsize::new(0));
    let barrier = RejectAllBarrier {
        hits: Arc::clone(&barrier_hits),
    };
    let denied = engine.canonize_branch(
        &world,
        &feat_b,
        &main_b,
        &CanonizeOptions::default(),
        Some(&barrier),
    );
    assert!(matches!(denied, Err(SpiError::RebasePreconditionBroken(_))));
    assert_eq!(barrier_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        engine.snapshot(&world, &main_b).unwrap().head_digest(),
        &diverged.new_head
    );

    // 2. Resimulated rebase succeeds and runs ODE + action cleanly on top of diverged main.
    let ok = engine
        .canonize_branch(
            &world,
            &feat_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "resim-ok".into(),
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(ok.strategy, CanonizeStrategy::Resimulated);
    let snap_after = engine.snapshot(&world, &main_b).unwrap();
    assert!((snap_after.current_time() - 1.5).abs() < 1e-9);
    assert!(snap_after
        .object_values("urn:test:det:gate1", "urn:test:det:status")
        .contains(&Term::NamedNode(NamedNode::new("urn:test:det:Released"))));

    // 3. Replaying `broken` against main (where gate1 is ALREADY Released!) must fail closed 409!
    let pre_broken = engine.canonize_branch(
        &world,
        &broken_b,
        &main_b,
        &CanonizeOptions::default(),
        None,
    );
    assert!(
        matches!(pre_broken, Err(SpiError::RebasePreconditionBroken(_))),
        "expected RebasePreconditionBroken when gate1 is already Released, got {pre_broken:?}"
    );
    assert_eq!(
        engine.snapshot(&world, &main_b).unwrap().head_digest(),
        &ok.new_head
    );
}

fn read_scalar_num(view: &dyn WorldView, subj: &str, pred: &str) -> f64 {
    match view.object_values(subj, pred).first() {
        Some(Term::Literal(l)) => l.lexical.parse::<f64>().unwrap(),
        other => panic!("missing scalar {subj}.{pred}: {other:?}"),
    }
}

fn run_determinism_scenario() -> (String, u64, u64, u64) {
    let bundle = nonlinear_det_bundle();
    let engine = WorldEngine::open_rdf_memory();
    let world = "wdet".to_string();
    let main_b = "main".to_string();
    let alt_b = "alt".to_string();

    let h0 = engine
        .init_branch_from_turtle(&world, &main_b, det_seed_ttl(), Some(bundle.clone()))
        .unwrap();
    let _ah0 = engine.fork_branch(&world, &main_b, &alt_b).unwrap();

    // Verify -0.0 and +0.0 time yield identical canonical head digest.
    let neg_zero_eng = WorldEngine::open_rdf_memory();
    let nh0 = neg_zero_eng
        .init_branch_from_turtle(&world, &main_b, det_seed_ttl(), Some(bundle.clone()))
        .unwrap();
    let rn = neg_zero_eng
        .commit_delta(
            &nh0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: main_b.clone(),
                new_time: Some(-0.0),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "nz".into(),
                actor: None,
                cause: "nz".into(),
            },
        )
        .unwrap();
    let pos_zero_eng = WorldEngine::open_rdf_memory();
    let ph0 = pos_zero_eng
        .init_branch_from_turtle(&world, &main_b, det_seed_ttl(), Some(bundle.clone()))
        .unwrap();
    let rp = pos_zero_eng
        .commit_delta(
            &ph0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: main_b.clone(),
                new_time: Some(0.0),
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "nz".into(),
                actor: None,
                cause: "nz".into(),
            },
        )
        .unwrap();
    assert_eq!(
        rn.new_head, rp.new_head,
        "-0.0 must normalize to 0.0 in canonical head"
    );

    // Step + ODE advance using det_math (exp/ln/pow) on alt, diverge main, canonize back.
    let inv = ActionInvocation {
        schema_id: "OpenSpillway".into(),
        actor: "ex:alice".into(),
        args: [
            ("actor".into(), ActionArgValue::Symbol("ex:alice".into())),
            ("gate".into(), ActionArgValue::Symbol("ex:gate1".into())),
        ]
        .into_iter()
        .collect(),
    };
    let _ = engine
        .step_action(&world, &alt_b, &inv, &bundle.action_schemas, "det-act")
        .unwrap();
    let _ = engine
        .advance_time(
            &world,
            &alt_b,
            1.25,
            &IntegrationBudget::default(),
            "det-adv",
        )
        .unwrap();

    let _ = engine
        .commit_delta(
            &h0,
            &WorldDelta {
                world_id: world.clone(),
                branch_id: main_b.clone(),
                quad_inserts: vec![Quad::triple(
                    Term::NamedNode(NamedNode::new("urn:test:det:tag")),
                    NamedNode::new("urn:test:det:val"),
                    Term::Literal(Literal {
                        lexical: "marker".into(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                )],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "det-div".into(),
                actor: None,
                cause: "mutate:div".into(),
            },
        )
        .unwrap();

    let merged = engine
        .canonize_branch(
            &world,
            &alt_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "det-merge".into(),
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    let snap = engine.snapshot(&world, &main_b).unwrap();
    let level = read_scalar_num(snap.as_ref(), "urn:test:det:pool", "urn:test:det:level");
    let cycles = read_scalar_num(snap.as_ref(), "urn:test:det:gate1", "urn:test:det:cycles");
    let time = snap.current_time();
    (
        merged.new_head,
        level.to_bits(),
        cycles.to_bits(),
        time.to_bits(),
    )
}

#[test]
fn wp_p2_1_multithread_multiprocess_frozen_determinism() {
    if std::env::var("RENA_WP_P2_1_DETERMINISM_WORKER").as_deref() == Ok("1") {
        let (head, lvl, cyc, tm) = run_determinism_scenario();
        println!("WORKER_RESULT|{head}|{lvl}|{cyc}|{tm}");
        return;
    }

    // 1. 8 concurrent threads must produce bit-identical IEEE-754 & head_digest outputs.
    let mut handles = Vec::new();
    for _ in 0..8 {
        handles.push(std::thread::spawn(run_determinism_scenario));
    }
    let mut thread_results = Vec::new();
    for h in handles {
        thread_results.push(h.join().unwrap());
    }
    let baseline = &thread_results[0];
    for (idx, r) in thread_results.iter().enumerate() {
        assert_eq!(r, baseline, "thread {idx} diverged from thread 0");
    }

    // 2. 4 independent child processes must produce bit-identical IEEE-754 & head_digest outputs.
    let exe = std::env::current_exe().unwrap();
    for proc_idx in 0..4 {
        let out = std::process::Command::new(&exe)
            .args([
                "--exact",
                "wp_p2_1_multithread_multiprocess_frozen_determinism",
                "--nocapture",
            ])
            .env("RENA_WP_P2_1_DETERMINISM_WORKER", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child worker {proc_idx} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let marker = stdout
            .lines()
            .find(|l| l.starts_with("WORKER_RESULT|"))
            .unwrap_or_else(|| panic!("worker {proc_idx} missing WORKER_RESULT: {stdout}"));
        let expected = format!(
            "WORKER_RESULT|{}|{}|{}|{}",
            baseline.0, baseline.1, baseline.2, baseline.3
        );
        assert_eq!(marker, expected, "child process {proc_idx} bit-diverged!");
    }

    // 3. Frozen IEEE-754 golden constant check (verified on Windows MSVC, pending Linux CI run).
    const GOLDEN_HEAD: &str = "v2:648e97bb6df372aaf0cc563a33375f4f9ddbdd09ec5bf82a2e5a4a6a0f50d7a8";
    const GOLDEN_LEVEL_BITS: u64 = 0x405a_2943_a50b_9294;
    assert_eq!(baseline.0, GOLDEN_HEAD, "canonical head golden mismatch");
    assert_eq!(
        baseline.1, GOLDEN_LEVEL_BITS,
        "det_math ODE level bits golden mismatch"
    );
    assert_eq!(baseline.2, 3.0_f64.to_bits());
    assert_eq!(baseline.3, 1.25_f64.to_bits());
}
