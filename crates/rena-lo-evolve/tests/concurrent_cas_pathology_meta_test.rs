// 覆盖:§causal-execution#RENA-CE-L2-02 EVO-META-001 (T-03, T-13)

use rena_lo_engine::{LoAwakenService, RowSecurityEngine, SchemaEpochService, SchemaLoadOptions};
use rena_lo_evolve::{refs_ops, runtime::LoRuntimeManager, LoEvolveService, SolverRegistry};
use rena_lo_spi::{
    AuthorityMode, CasTarget, EvolveRequestDto, ForkRequest, HybridHorizonSpec,
    HybridTieBreakPolicy, LoRef, RefKindTag, ScheduledActionPayload, UnifiedScheduledEvent,
};
use rena_rdf::parser::RdfFormat;
use rena_storage::{MemoryDataset, PrincipalMarkings, RlsPrincipalTier};
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier, Mutex};

fn admin() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    }
}

#[test]
fn evo_meta_001_bare_rmw_reproduces_lost_update_while_evolve_cas_allows_exactly_one_winner() {
    // 1. Bare unguarded read-modify-write control stub MUST reproduce lost update under deterministic barrier.
    let shared = Arc::new(Mutex::new(100i64));
    let bar = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for delta in [-60i64, -50i64] {
        let s = Arc::clone(&shared);
        let b = Arc::clone(&bar);
        handles.push(std::thread::spawn(move || {
            let observed = *s.lock().unwrap();
            b.wait();
            *s.lock().unwrap() = observed + delta;
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let final_bare = *shared.lock().unwrap();
    assert!(
        final_bare != -10,
        "barrier control stub must reproduce lost update, got {final_bare}"
    );

    // 2. Formal LoEvolveService with same expected head under 2-thread barrier MUST yield 1 winner + 1 409 conflict.
    let ds = Arc::new(MemoryDataset::new(1));
    let ep = Arc::new(SchemaEpochService::new());
    ep.publish_epoch_with_options(
        ds.as_ref(),
        1,
        "default",
        b"@prefix ex: <https://example.org/sc#> .\nex:W1 ex:stock 100.0 .",
        RdfFormat::Turtle,
        false,
        Some(0),
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .unwrap();
    let rt_mgr = Arc::new(LoRuntimeManager::new());
    let rt = rt_mgr.resolve("default", 1).unwrap();
    let br = refs_ops::fork_ref(
        &ds,
        1,
        "default",
        &rt,
        &ep,
        ForkRequest {
            kind: RefKindTag::Branch,
            name: Some("race-br".into()),
            base_ref: LoRef::Canonical { generations: None },
            ttl_ms: None,
            persistent: true,
            initial_adds: vec![],
            initial_deletes: vec![],
        },
        None,
    )
    .unwrap();
    let initial_head = br.etag.clone().unwrap().trim_matches('"').to_string();
    let svc = Arc::new(LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(Arc::clone(&ep))),
        Arc::new(RowSecurityEngine::new()),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        rt_mgr,
    ));

    let bar2 = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for (idx, delta) in [(-60.0, "d1"), (-50.0, "d2")].into_iter().enumerate() {
        let s = Arc::clone(&svc);
        let d = Arc::clone(&ds);
        let b = Arc::clone(&bar2);
        let head = initial_head.clone();
        let target = br.reference.clone();
        workers.push(std::thread::spawn(move || {
            let req = EvolveRequestDto {
                target_ref: Some(target),
                initial_adds: vec![],
                initial_deletes: vec![],
                schedule_events: vec![UnifiedScheduledEvent {
                    event_id: format!("ev-{idx}-{}", delta.1),
                    due_sim_time: Some(0.0),
                    due_tick: None,
                    priority: 10,
                    cancelled: false,
                    payload: ScheduledActionPayload::AdjustScalarStock {
                        entity_iri: "https://example.org/sc#W1".into(),
                        property_iri: "https://example.org/sc#stock".into(),
                        delta: delta.0,
                        unit: None,
                        clamp_zero_with_shortfall_prop: None,
                    },
                }],
                horizon: HybridHorizonSpec {
                    advance_sim_time: 0.0,
                    max_ticks: 4,
                    comm_dt: None,
                    ode_solver_id: "rena.solver.discrete_event.v1".into(),
                    integration_dt: 0.1,
                    root_tol: 1e-9,
                    max_substeps: 100,
                    max_hybrid_hops: 8,
                    tie_break: HybridTieBreakPolicy::PriorityThenLexical,
                },
                dry_run: false,
                cas: Some(CasTarget {
                    head_digest: Some(head),
                    ..Default::default()
                }),
                idempotency_key: None,
                emit_prediction_receipts_for: vec![],
            };
            b.wait();
            s.execute_evolve(d.as_ref(), 1, "default", &admin(), true, &req, None)
        }));
    }
    let results: Vec<_> = workers.into_iter().map(|h| h.join().unwrap()).collect();
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let err_count = results.iter().filter(|r| r.is_err()).count();
    assert_eq!(ok_count, 1, "exactly one concurrent CAS writer must win");
    assert_eq!(err_count, 1, "losing concurrent CAS writer must get 409");
}
