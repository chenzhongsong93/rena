use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::MemoryDataset;
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_kernel::WorldKernel;
use rena_world_spi::{
    ActionArgValue, ActionInvocation, ActionParamSpec, ActionSchema, CanonizeOptions,
    CanonizeStrategy, CommittedEvent, EpistemicEngine, EventVisibility, GateUpdate, GraphEffect,
    MechanismBundle, ObservabilityLevel, ObservabilityRule, SpiError, StepReceiptMeta, WorldDelta,
    WorldStore, WriteGate, WriteGateMode,
};
use rena_world_store_mem::MemoryWorldStore;
use rena_world_store_rdf::RdfWorldStore;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn dual_track_ttl() -> &'static [u8] {
    br#"
@prefix ex: <urn:test:dt:> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
ex:stationedAt rdfs:subPropertyOf rmeta:coPresence .
ex:room1 a ex:Location .
ex:far1 a ex:Location .
ex:alice a ex:Actor ; ex:stationedAt ex:room1 .
ex:bob a ex:Actor ; ex:stationedAt ex:room1 .
ex:dave a ex:Actor ; ex:stationedAt ex:room1 .
ex:carol a ex:Actor ; ex:stationedAt ex:far1 .
ex:door a ex:Door ; ex:lockState ex:Unlocked ; ex:secretCode "alpha" .
"#
}

fn dual_track_bundle() -> MechanismBundle {
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "wp-p2-2a-dual-track".into(),
        observability: vec![ObservabilityRule {
            target_class: None,
            predicate: "ex:secretCode".into(),
            level: ObservabilityLevel::Private,
        }],
        action_schemas: vec![
            ActionSchema {
                id: "CovertLock".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "ex:Actor"),
                    ActionParamSpec::new("door", "ex:Door"),
                ],
                preconditions: vec!["door.lockState == ex:Unlocked".into()],
                effects: vec![GraphEffect::SetProperty {
                    target: "door".into(),
                    predicate: "ex:lockState".into(),
                    value: "ex:Locked".into(),
                }],
                visibility: EventVisibility::Covert,
            },
            ActionSchema {
                id: "ForceOpen".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "ex:Actor"),
                    ActionParamSpec::new("door", "ex:Door"),
                ],
                preconditions: vec![],
                effects: vec![GraphEffect::SetProperty {
                    target: "door".into(),
                    predicate: "ex:lockState".into(),
                    value: "ex:ForcedOpen".into(),
                }],
                visibility: EventVisibility::PublicByExposure,
            },
            ActionSchema {
                id: "InspectArmed".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "ex:Actor"),
                    ActionParamSpec::new("door", "ex:Door"),
                ],
                preconditions: vec!["door.lockState == ex:Locked".into()],
                effects: vec![],
                visibility: EventVisibility::PublicByExposure,
            },
            ActionSchema {
                id: "CheckSecretNe".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "ex:Actor"),
                    ActionParamSpec::new("door", "ex:Door"),
                ],
                preconditions: vec!["door.secretCode != \"0000\"".into()],
                effects: vec![],
                visibility: EventVisibility::PublicByExposure,
            },
        ],
        ..MechanismBundle::default()
    }
}

fn setup_kernel() -> (
    Arc<RdfWorldStore<MemoryDataset>>,
    WorldKernel,
    Vec<ActionSchema>,
) {
    let store = Arc::new(RdfWorldStore::new(Arc::new(MemoryDataset::new(0))));
    let bundle = dual_track_bundle();
    let schemas = bundle.action_schemas.clone();
    store
        .init_branch_from_turtle("wdt", "main", dual_track_ttl(), Some(bundle))
        .unwrap();
    let kernel = WorldKernel::new(
        store.clone(),
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    );
    (store, kernel, schemas)
}

#[test]
fn oblivious_overwrite_u1_unlock_error_sanitization_and_private_ne_fail_closed() {
    let (_store, kernel, schemas) = setup_kernel();
    let w = "wdt".to_string();
    let b = "main".to_string();

    // 1. Alice executes CovertLock -> door.lockState = ex:Locked; bob sees missing; 0 duplicate values.
    kernel
        .apply_action_step(
            &w,
            &b,
            &ActionInvocation {
                schema_id: "CovertLock".into(),
                actor: "ex:alice".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:alice".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_cov",
        )
        .unwrap();

    let snap = kernel.snapshot(&w, &b).unwrap();
    let lock_vals: Vec<_> = snap
        .object_values("urn:test:dt:door", "urn:test:dt:lockState")
        .into_iter()
        .collect();
    assert_eq!(lock_vals.len(), 1);
    assert_eq!(
        lock_vals[0],
        Term::NamedNode(NamedNode::new("urn:test:dt:Locked"))
    );

    let av_bob = kernel.project_actor_view(&w, &b, &"ex:bob".into()).unwrap();
    assert!(!av_bob
        .visible_facts
        .iter()
        .any(|(s, p, _)| s == "urn:test:dt:door" && p == "urn:test:dt:lockState"));
    // Planner ground_actions_for uses actor_view only -> bob cannot see Locked to ground InspectArmed!
    let grounded_bob = kernel
        .ground_actions_for(&w, &b, &"ex:bob".into(), &schemas)
        .unwrap();
    assert!(!grounded_bob.iter().any(|g| g.schema_id == "InspectArmed"));

    // 2. Sanitized precondition error: CovertLock fails again without leaking "lockState"/"Unlocked"/"Locked".
    let err = kernel
        .apply_action_step(
            &w,
            &b,
            &ActionInvocation {
                schema_id: "CovertLock".into(),
                actor: "ex:bob".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:bob".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_fail",
        )
        .unwrap_err();
    match err {
        SpiError::PreconditionFailed(msg) => {
            assert!(!msg.contains("lockState"));
            assert!(!msg.contains("Unlocked"));
            assert!(!msg.contains("Locked"));
        }
        other => panic!("expected sanitized PreconditionFailed, got {other:?}"),
    }

    // 3. Static Private `!=` fails closed for bob when unrevealed.
    let err_priv = kernel
        .apply_action_step(
            &w,
            &b,
            &ActionInvocation {
                schema_id: "CheckSecretNe".into(),
                actor: "ex:bob".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:bob".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_priv_ne",
        )
        .unwrap_err();
    assert!(matches!(err_priv, SpiError::PreconditionFailed(_)));

    // 4. U1 physical precondition read unions O_step (bob & colocated dave unlock; distant carol stays missing).
    kernel
        .apply_action_step(
            &w,
            &b,
            &ActionInvocation {
                schema_id: "InspectArmed".into(),
                actor: "ex:bob".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:bob".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_u1",
        )
        .unwrap();
    for obs in ["ex:alice", "ex:bob", "ex:dave"] {
        let av = kernel.project_actor_view(&w, &b, &obs.into()).unwrap();
        assert!(av
            .visible_facts
            .iter()
            .any(|(s, p, _)| s == "urn:test:dt:door" && p == "urn:test:dt:lockState"));
    }
    let av_carol = kernel
        .project_actor_view(&w, &b, &"ex:carol".into())
        .unwrap();
    assert!(!av_carol
        .visible_facts
        .iter()
        .any(|(s, p, _)| s == "urn:test:dt:door" && p == "urn:test:dt:lockState"));

    // 5. Oblivious carol executes ForceOpen -> old ex:Locked cleanly deleted, 0 duplicates, gate cleared.
    kernel
        .apply_action_step(
            &w,
            &b,
            &ActionInvocation {
                schema_id: "ForceOpen".into(),
                actor: "ex:carol".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:carol".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_force",
        )
        .unwrap();
    let snap_after = kernel.snapshot(&w, &b).unwrap();
    let vals_after = snap_after.object_values("urn:test:dt:door", "urn:test:dt:lockState");
    assert_eq!(vals_after.len(), 1);
    assert_eq!(
        vals_after[0],
        Term::NamedNode(NamedNode::new("urn:test:dt:ForcedOpen"))
    );
    assert!(snap_after.write_gates().is_empty());
    let av_carol_after = kernel
        .project_actor_view(&w, &b, &"ex:carol".into())
        .unwrap();
    assert!(av_carol_after
        .visible_facts
        .iter()
        .any(|(s, p, _)| s == "urn:test:dt:door" && p == "urn:test:dt:lockState"));
}

#[test]
fn canonize_resimulated_and_fast_forward_preserve_gates() {
    let (store, kernel, schemas) = setup_kernel();
    let w = "wdt".to_string();
    let main_b = "main".to_string();
    let alt_b = "alt".to_string();

    let h_main0 = kernel.snapshot(&w, &main_b).unwrap().head_digest().clone();
    let _h_alt0 = kernel.fork_branch(&w, &main_b, &alt_b).unwrap();
    kernel
        .apply_action_step(
            &w,
            &alt_b,
            &ActionInvocation {
                schema_id: "CovertLock".into(),
                actor: "ex:alice".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:alice".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_alt_cov",
        )
        .unwrap();

    // Advance main with a disjoint note so canonize_branch(alt -> main) must Resimulate.
    let r_main = store
        .commit_cas(
            &h_main0,
            &WorldDelta {
                world_id: w.clone(),
                branch_id: main_b.clone(),
                quad_inserts: vec![Quad::triple(
                    Term::NamedNode(NamedNode::new("urn:test:dt:room1")),
                    NamedNode::new("urn:test:dt:memo"),
                    Term::Literal(Literal {
                        lexical: "quiet".into(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                )],
                ..WorldDelta::default()
            },
            &StepReceiptMeta {
                operation_id: "main_memo".into(),
                actor: None,
                cause: "disjoint".into(),
            },
        )
        .unwrap();
    assert_ne!(r_main.new_head, h_main0);

    let rec = kernel
        .canonize_branch(
            &w,
            &alt_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "can_resim".into(),
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(rec.strategy, CanonizeStrategy::Resimulated);

    let snap_main = kernel.snapshot(&w, &main_b).unwrap();
    assert_eq!(snap_main.write_gates().len(), 1);
    let av_bob = kernel
        .project_actor_view(&w, &main_b, &"ex:bob".into())
        .unwrap();
    assert!(!av_bob
        .visible_facts
        .iter()
        .any(|(s, p, _)| s == "urn:test:dt:door" && p == "urn:test:dt:lockState"));
    let av_alice = kernel
        .project_actor_view(&w, &main_b, &"ex:alice".into())
        .unwrap();
    assert!(av_alice
        .visible_facts
        .iter()
        .any(|(s, p, _)| s == "urn:test:dt:door" && p == "urn:test:dt:lockState"));

    // FastForward from a clean fork carrying a public action cleanly clears gate.
    let ff_b = "ff_branch".to_string();
    kernel.fork_branch(&w, &main_b, &ff_b).unwrap();
    kernel
        .apply_action_step(
            &w,
            &ff_b,
            &ActionInvocation {
                schema_id: "ForceOpen".into(),
                actor: "ex:carol".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ex:carol".into())),
                    ("door".into(), ActionArgValue::Symbol("ex:door".into())),
                ]),
            },
            &schemas,
            "op_ff_force",
        )
        .unwrap();
    let rec_ff = kernel
        .canonize_branch(
            &w,
            &ff_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "can_ff".into(),
                ..CanonizeOptions::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(rec_ff.strategy, CanonizeStrategy::FastForward);
    assert!(kernel
        .snapshot(&w, &main_b)
        .unwrap()
        .write_gates()
        .is_empty());
}

#[test]
fn mem_and_rdf_head_digest_match_and_projection_enforces_missing_for_non_observers() {
    let mem = MemoryWorldStore::new();
    let rdf = RdfWorldStore::new(Arc::new(MemoryDataset::new(0)));
    let epi = DefaultEpistemicEngine;
    let w = "w_parity".to_string();
    let b = "main".to_string();

    let h_mem0 = mem
        .init_branch_from_turtle(&w, &b, dual_track_ttl(), None)
        .unwrap();
    let h_rdf0 = rdf
        .init_branch_from_turtle(&w, &b, dual_track_ttl(), None)
        .unwrap();
    assert_eq!(h_mem0, h_rdf0);

    let gate = WriteGate {
        subject: Term::NamedNode(NamedNode::new("urn:test:dt:door")),
        predicate: NamedNode::new("urn:test:dt:note"),
        object: Term::Literal(Literal {
            lexical: "secret-1".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
        mode: WriteGateMode::Covert,
        observers: BTreeSet::from(["urn:test:dt:alice".into()]),
    };
    let d1 = WorldDelta {
        world_id: w.clone(),
        branch_id: b.clone(),
        new_time: Some(1.0),
        quad_inserts: vec![Quad::triple(
            gate.subject.clone(),
            gate.predicate.clone(),
            gate.object.clone(),
        )],
        events: vec![CommittedEvent {
            event_id: "ev_cov".into(),
            kind: "action:WriteNote".into(),
            time: 1.0,
            target_entity: "urn:test:dt:door".into(),
            cause_ref: Some("urn:test:dt:alice".into()),
            summary: "covert".into(),
            head_digest: String::new(),
            visibility: EventVisibility::Covert,
            reveal_cursor: None,
        }],
        gate_updates: vec![GateUpdate::Set(gate.clone())],
        ..WorldDelta::default()
    };
    let meta1 = StepReceiptMeta {
        operation_id: "p1".into(),
        actor: Some("urn:test:dt:alice".into()),
        cause: "covert".into(),
    };
    let r_mem1 = mem.commit_cas(&h_mem0, &d1, &meta1).unwrap();
    let r_rdf1 = rdf.commit_cas(&h_rdf0, &d1, &meta1).unwrap();
    assert_eq!(r_mem1.new_head, r_rdf1.new_head);

    let snap_rdf1 = rdf.snapshot(&w, &b).unwrap();
    assert!(epi
        .project_view(snap_rdf1.as_ref(), &"ex:alice".into())
        .unwrap()
        .visible_facts
        .iter()
        .any(|(_, p, _)| p == "urn:test:dt:note"));
    assert!(!epi
        .project_view(snap_rdf1.as_ref(), &"ex:bob".into())
        .unwrap()
        .visible_facts
        .iter()
        .any(|(_, p, _)| p == "urn:test:dt:note"));

    let d2 = WorldDelta {
        world_id: w,
        branch_id: b,
        new_time: Some(2.0),
        events: vec![CommittedEvent {
            event_id: "ev_wit".into(),
            kind: "action:ShareNote".into(),
            time: 2.0,
            target_entity: "urn:test:dt:door".into(),
            cause_ref: Some("urn:test:dt:alice".into()),
            summary: "witness".into(),
            head_digest: String::new(),
            visibility: EventVisibility::Witnesses(BTreeSet::from([
                "urn:test:dt:alice".into(),
                "urn:test:dt:bob".into(),
            ])),
            reveal_cursor: None,
        }],
        gate_updates: vec![GateUpdate::UnionObservers {
            key: (gate.subject, gate.predicate, gate.object),
            observers: BTreeSet::from(["urn:test:dt:bob".into()]),
        }],
        ..WorldDelta::default()
    };
    let meta2 = StepReceiptMeta {
        operation_id: "p2".into(),
        actor: Some("urn:test:dt:alice".into()),
        cause: "witness".into(),
    };
    let r_mem2 = mem.commit_cas(&r_mem1.new_head, &d2, &meta2).unwrap();
    let r_rdf2 = rdf.commit_cas(&r_rdf1.new_head, &d2, &meta2).unwrap();
    assert_eq!(r_mem2.new_head, r_rdf2.new_head);
}

#[test]
fn t02_t05_same_timestamp_repeated_action_observers_and_canonize_resimulated() {
    let store = Arc::new(RdfWorldStore::new(Arc::new(MemoryDataset::new(0))));
    let mut bundle = dual_track_bundle();
    bundle.action_schemas.push(ActionSchema {
        id: "SignalRoom".into(),
        parameters: vec![
            ActionParamSpec::new("area", "ex:Location"),
            ActionParamSpec::new("who", "ex:Actor"),
        ],
        preconditions: vec![],
        effects: vec![GraphEffect::SetProperty {
            target: "door".into(),
            predicate: "ex:lockState".into(),
            value: "ex:ForcedOpen".into(),
        }],
        visibility: EventVisibility::PublicByExposure,
    });
    // Use door's property via PublicAtLocation over `area=ex:room1` (where alice/bob/dave are stationed).
    if let Some(last) = bundle.action_schemas.last_mut() {
        last.effects = vec![GraphEffect::SetProperty {
            target: "area".into(),
            predicate: "ex:signal".into(),
            value: "ex:Lit".into(),
        }];
    }
    let schemas = bundle.action_schemas.clone();
    store
        .init_branch_from_turtle("wdt", "main", dual_track_ttl(), Some(bundle))
        .unwrap();
    let kernel = WorldKernel::new(
        store.clone(),
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    );
    let w = "wdt".to_string();
    let main_b = "main".to_string();
    let h0 = store.snapshot(&w, &main_b).unwrap().head_digest().clone();

    // Fork a branch from h0 before executing SignalRoom at t=0.0 on main.
    let whatif_b = "whatif".to_string();
    kernel.fork_branch(&w, &main_b, &whatif_b).unwrap();

    let inv = |actor: &str| ActionInvocation {
        schema_id: "SignalRoom".into(),
        actor: actor.into(),
        args: BTreeMap::from([
            ("area".into(), ActionArgValue::Symbol("ex:room1".into())),
            ("who".into(), ActionArgValue::Symbol(actor.into())),
        ]),
    };

    // Execute SignalRoom twice on main at identical timestamp t=0.0.
    let c1 = kernel
        .apply_action_step(&w, &main_b, &inv("ex:alice"), &schemas, "op-sig-1")
        .unwrap();
    let c2 = kernel
        .apply_action_step(&w, &main_b, &inv("ex:bob"), &schemas, "op-sig-2")
        .unwrap();
    assert_ne!(c1.new_head, c2.new_head);

    let snap_main = store.snapshot(&w, &main_b).unwrap();
    let meta_main = store.branch_metadata(&w, &main_b).unwrap();
    assert_eq!(meta_main.head_digest, *snap_main.head_digest());
    let ids: Vec<String> = snap_main.events().into_iter().map(|e| e.event_id).collect();
    assert_eq!(ids, vec!["act:SignalRoom:0", "act:SignalRoom:0.s000002"]);

    // T-02: distinct event_ids generate distinct observer cognition assertion IDs for bob.
    let epi = DefaultEpistemicEngine;
    let mut obs_ids = BTreeSet::new();
    for ev in &snap_main.events() {
        for d in epi.propagate_observation(snap_main.as_ref(), ev).unwrap() {
            if d.actor.ends_with("bob") {
                obs_ids.insert(d.assertion.id);
            }
        }
    }
    assert_eq!(obs_ids.len(), 2);

    // T-05: whatif also runs SignalRoom at t=0.0 (gets act:SignalRoom:0), then Resimulated canonize onto main.
    kernel
        .apply_action_step(&w, &whatif_b, &inv("ex:dave"), &schemas, "op-whatif-1")
        .unwrap();
    assert_ne!(h0, meta_main.head_digest);
    let canon = kernel
        .canonize_branch(
            &w,
            &whatif_b,
            &main_b,
            &CanonizeOptions {
                operation_id: "canon-sig".into(),
                actor: Some("ex:dave".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(canon.strategy, CanonizeStrategy::Resimulated);

    let after_snap = store.snapshot(&w, &main_b).unwrap();
    let after_meta = store.branch_metadata(&w, &main_b).unwrap();
    assert_eq!(after_meta.head_digest, *after_snap.head_digest());
    let after_ids: Vec<String> = after_snap
        .events()
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert_eq!(
        after_ids,
        vec![
            "act:SignalRoom:0",
            "act:SignalRoom:0.s000002",
            "act:SignalRoom:0.s000003"
        ]
    );
}
