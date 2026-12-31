// 覆盖:§causal-execution#RENA-CE-L2-02 EVO-L1-001..005 (T-03, T-04)
// 覆盖:§system-dynamics#RENA-SD-LO-02 EVO-L1-001..005 (T-03, T-04)

use rena_lo_engine::{LoAwakenService, RowSecurityEngine, SchemaEpochService, SchemaLoadOptions};
use rena_lo_evolve::{
    branch_store, clock, refs_commit, refs_ops, runtime::LoRuntimeManager, LoEvolveService,
    SolverRegistry,
};
use rena_lo_spi::{
    AuthorityMode, EvolveRequestDto, ForkRequest, HybridHorizonSpec, HybridTieBreakPolicy,
    HybridTime, LoRef, RefKindTag, RefResolverReadPort, ScheduledActionPayload,
    UnifiedScheduledEvent,
};
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{
    Dataset, DiskDataset, Graph, MemoryDataset, PrincipalMarkings, RlsPrincipalTier, WriteTx,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

fn admin_caller() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    }
}

fn default_horizon(solver_id: &str, advance_sim_time: f64) -> HybridHorizonSpec {
    HybridHorizonSpec {
        advance_sim_time,
        max_ticks: 16,
        comm_dt: None,
        ode_solver_id: solver_id.into(),
        integration_dt: 0.1,
        root_tol: 1e-9,
        max_substeps: 5000,
        max_hybrid_hops: 32,
        tie_break: HybridTieBreakPolicy::PriorityThenLexical,
    }
}

fn turtle_str_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

#[test]
fn evo_l1_001_solver_registry_discovers_three_deterministic_solvers_and_rejects_unknown() {
    let reg = SolverRegistry::with_builtin_deterministic_solvers().expect("boot self-check");
    let ids: Vec<String> = reg
        .list_descriptors()
        .into_iter()
        .map(|d| d.solver_id)
        .collect();
    assert_eq!(
        ids,
        vec![
            "rena.solver.discrete_event.v1",
            "rena.solver.ode_rk4.v1",
            "rena.solver.ode_rk45.v1"
        ]
    );
    assert!(reg.get("rena.solver.unknown.v9").is_none());

    let ep = Arc::new(SchemaEpochService::new());
    let svc = LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(ep)),
        Arc::new(RowSecurityEngine::new()),
        Arc::new(reg),
        Arc::new(LoRuntimeManager::new()),
    );
    let ds = Arc::new(MemoryDataset::new(1));
    let req = EvolveRequestDto {
        target_ref: None,
        initial_adds: vec![],
        initial_deletes: vec![],
        schedule_events: vec![],
        horizon: default_horizon("rena.solver.unknown.v9", 1.0),
        dry_run: true,
        cas: None,
        idempotency_key: None,
        emit_prediction_receipts_for: vec![],
    };
    let err = svc
        .execute_evolve(ds.as_ref(), 1, "default", &admin_caller(), true, &req, None)
        .unwrap_err();
    assert!(format!("{err:?}").contains("unknown_solver"));
}

#[test]
fn evo_l1_002_hybrid_time_normalization_and_monotonic_ordering() {
    let mut t = HybridTime {
        tick: 0,
        sim_time: -0.0,
        time_unit: "day".into(),
    };
    t.validate_and_normalize().expect("normalizes -0.0");
    assert!(t.sim_time.is_sign_positive());

    let mut bad = HybridTime {
        tick: 0,
        sim_time: f64::NAN,
        time_unit: "day".into(),
    };
    assert!(bad.validate_and_normalize().is_err());

    let other_unit = HybridTime {
        tick: 1,
        sim_time: 0.0,
        time_unit: "hour".into(),
    };
    assert!(t.cmp_super_dense(&other_unit).is_err());

    let later = HybridTime {
        tick: 2,
        sim_time: 0.0,
        time_unit: "day".into(),
    };
    assert_eq!(t.cmp_super_dense(&later).unwrap(), std::cmp::Ordering::Less);
}

#[test]
fn evo_l1_003_open_dimensional_check_rejects_mismatched_units_and_accepts_conversions() {
    let ep = Arc::new(SchemaEpochService::new());
    let svc = LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(Arc::clone(&ep))),
        Arc::new(RowSecurityEngine::new()),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        Arc::new(LoRuntimeManager::new()),
    );
    let ds = Arc::new(MemoryDataset::new(1));
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        Term::NamedNode(NamedNode::new("https://example.org/sc#Warehouse")),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
        NamedNode::new("https://example.org/sc#inventoryStock"),
        clock::double_lit(100.0),
    ))
    .unwrap();
    tx.commit().unwrap();

    // 1. Mismatched currency/day vs kg stock -> 422 dimension_unit_mismatch.
    let bad_mech = json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "dim-mismatch",
        "dimensions": {
            "base": ["kg", "currency", "day"],
            "conversions": [],
            "property_units": { "https://example.org/sc#inventoryStock": "kg" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.1, "horizon_days": 2.0 },
        "flow_templates": [{
            "id": "bad_flow",
            "description": "currency inflow into kg stock",
            "match": { "entity_type": "https://example.org/sc#Warehouse", "var": "w" },
            "inflow": { "target": "w", "stock": "https://example.org/sc#inventoryStock" },
            "rate_expression": "5.0[currency/day]",
            "rate_unit": "currency/day"
        }],
        "threshold_rules": [],
        "action_schemas": [],
        "stock_boundaries": [{
            "entity_type": "https://example.org/sc#Warehouse",
            "stock": "https://example.org/sc#inventoryStock",
            "min": 0.0,
            "max": 1000.0,
            "kind": "strict_invariant"
        }],
        "anchors": []
    });
    let bad_ttl = format!(
        "@prefix lo-sys: <urn:rena:lo:sys#> .\n<urn:rena:lo:mech> lo-sys:mechanismsJson \"{}\" .",
        turtle_str_escape(&bad_mech.to_string())
    );
    ep.publish_epoch(
        ds.as_ref(),
        1,
        "default",
        bad_ttl.as_bytes(),
        RdfFormat::Turtle,
        false,
        Some(0),
    )
    .expect("publish epoch 1");
    let req = EvolveRequestDto {
        target_ref: None,
        initial_adds: vec![],
        initial_deletes: vec![],
        schedule_events: vec![],
        horizon: default_horizon("rena.solver.ode_rk45.v1", 1.0),
        dry_run: true,
        cas: None,
        idempotency_key: None,
        emit_prediction_receipts_for: vec![],
    };
    let err = svc
        .execute_evolve(ds.as_ref(), 1, "default", &admin_caller(), true, &req, None)
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("dimension_unit_mismatch"),
        "expected dimension_unit_mismatch, got {err:?}"
    );

    // 2. Compatible declared conversion ton -> kg (factor 1000.0) succeeds.
    let ok_mech = json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "dim-convert-ok",
        "dimensions": {
            "base": ["kg", "ton", "day"],
            "conversions": [{ "from": "ton", "to": "kg", "factor": 1000.0 }],
            "property_units": { "https://example.org/sc#inventoryStock": "kg" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.1, "horizon_days": 2.0 },
        "flow_templates": [{
            "id": "ton_inflow",
            "description": "ton inflow converted into kg stock",
            "match": { "entity_type": "https://example.org/sc#Warehouse", "var": "w" },
            "inflow": { "target": "w", "stock": "https://example.org/sc#inventoryStock" },
            "rate_expression": "5.0[ton/day]",
            "rate_unit": "ton/day"
        }],
        "threshold_rules": [],
        "action_schemas": [],
        "stock_boundaries": [{
            "entity_type": "https://example.org/sc#Warehouse",
            "stock": "https://example.org/sc#inventoryStock",
            "min": 0.0,
            "max": 10000.0,
            "kind": "strict_invariant"
        }],
        "anchors": []
    });
    let ok_ttl = format!(
        "@prefix lo-sys: <urn:rena:lo:sys#> .\n<urn:rena:lo:mech> lo-sys:mechanismsJson \"{}\" .",
        turtle_str_escape(&ok_mech.to_string())
    );
    ep.publish_epoch(
        ds.as_ref(),
        1,
        "default",
        ok_ttl.as_bytes(),
        RdfFormat::Turtle,
        false,
        Some(1),
    )
    .expect("publish epoch 2");
    let ok_resp = svc
        .execute_evolve(ds.as_ref(), 1, "default", &admin_caller(), true, &req, None)
        .expect("declared conversion must pass");
    assert_eq!(ok_resp.final_clock.sim_time, 1.0);
}

#[test]
fn evo_l1_004_rk45_delay3_cancellable_event_and_disk_cold_replay() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
    let ep = Arc::new(SchemaEpochService::new());
    let rt_mgr = Arc::new(LoRuntimeManager::new());
    let rt = rt_mgr.resolve("default", 1).unwrap();
    let svc = LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(Arc::clone(&ep))),
        Arc::new(RowSecurityEngine::new()),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        Arc::clone(&rt_mgr),
    );
    let _ = (
        branch_store::read_branch_meta::<<DiskDataset as Dataset>::G>,
        refs_commit::list_refs::<DiskDataset>,
        refs_ops::parse_ref_spec::<DiskDataset>,
    );

    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        Term::NamedNode(NamedNode::new("https://example.org/sc#Warehouse")),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
        NamedNode::new("https://example.org/sc#inventoryStock"),
        clock::double_lit(100.0),
    ))
    .unwrap();
    tx.commit().unwrap();

    let mech = json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "sc-delay3-rk45",
        "dimensions": {
            "base": ["kg", "day"],
            "conversions": [],
            "property_units": { "https://example.org/sc#inventoryStock": "kg" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.1, "horizon_days": 5.0 },
        "flow_templates": [{
            "id": "delayed_inflow",
            "description": "3rd-order Erlang delayed replenishment",
            "match": { "entity_type": "https://example.org/sc#Warehouse", "var": "w" },
            "inflow": { "target": "w", "stock": "https://example.org/sc#inventoryStock" },
            "rate_expression": "delay3(10.0[kg/day], 2.0, 0.0[kg/day])",
            "rate_unit": "kg/day"
        }],
        "threshold_rules": [],
        "action_schemas": [],
        "stock_boundaries": [{
            "entity_type": "https://example.org/sc#Warehouse",
            "stock": "https://example.org/sc#inventoryStock",
            "min": 0.0,
            "max": 10000.0,
            "kind": "strict_invariant"
        }],
        "anchors": []
    });
    let ttl = format!(
        "@prefix lo-sys: <urn:rena:lo:sys#> .\n<urn:rena:lo:mech> lo-sys:mechanismsJson \"{}\" .",
        turtle_str_escape(&mech.to_string())
    );
    ep.publish_epoch_with_options(
        ds.as_ref(),
        1,
        "default",
        ttl.as_bytes(),
        RdfFormat::Turtle,
        false,
        Some(0),
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .expect("publish epoch");

    let br = refs_ops::fork_ref(
        &ds,
        1,
        "default",
        &rt,
        &ep,
        ForkRequest {
            kind: RefKindTag::Branch,
            name: Some("whatif-sc".into()),
            base_ref: LoRef::Canonical { generations: None },
            ttl_ms: None,
            persistent: true,
            initial_adds: vec![],
            initial_deletes: vec![],
        },
        None,
    )
    .unwrap();

    // Pre-schedule ord-1 (+50 at t=1.5), then cancel it at t=1.0 with higher priority.
    let events = vec![
        UnifiedScheduledEvent {
            event_id: "ord-1".into(),
            due_sim_time: Some(1.5),
            due_tick: None,
            priority: 10,
            cancelled: false,
            payload: ScheduledActionPayload::AdjustScalarStock {
                entity_iri: "https://example.org/sc#W1".into(),
                property_iri: "https://example.org/sc#inventoryStock".into(),
                delta: 50.0,
                unit: Some("kg".into()),
                clamp_zero_with_shortfall_prop: None,
            },
        },
        UnifiedScheduledEvent {
            event_id: "cancel-ord".into(),
            due_sim_time: Some(1.0),
            due_tick: None,
            priority: 100,
            cancelled: false,
            payload: ScheduledActionPayload::CancelScheduledEvent {
                target_event_id: "ord-1".into(),
                reason: Some("disruption".into()),
            },
        },
    ];
    let mut horizon = default_horizon("rena.solver.ode_rk45.v1", 2.0);
    horizon.comm_dt = Some(1.0);
    let req = EvolveRequestDto {
        target_ref: Some(br.reference.clone()),
        initial_adds: vec![],
        initial_deletes: vec![],
        schedule_events: events,
        horizon,
        dry_run: false,
        cas: None,
        idempotency_key: Some("evo-sc-001".into()),
        emit_prediction_receipts_for: vec![],
    };
    let resp = svc
        .execute_evolve(ds.as_ref(), 1, "default", &admin_caller(), true, &req, None)
        .unwrap();
    assert!(resp.committed);
    assert_eq!(resp.final_clock.sim_time, 2.0);
    assert!(resp.final_clock.tick >= 1);
    assert!(
        resp.segments
            .iter()
            .any(|s| s.cancelled_event_ids.contains(&"ord-1".to_string())),
        "ord-1 must be cancelled at t=1.0 before t=1.5 execution"
    );
    let final_stock = resp
        .tracked_stocks_final
        .get("https://example.org/sc#W1|https://example.org/sc#inventoryStock")
        .copied()
        .expect("stock tracked");
    assert!(
        final_stock > 100.0 && final_stock < 140.0,
        "expected delayed inflow without +50 ord-1, got {final_stock}"
    );

    drop(svc);
    drop(rt);
    drop(rt_mgr);
    drop(ds);

    // Cold reopen must preserve both branch metadata and persisted HybridTime clock.
    let ds2 = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
    let snap2 = ds2.default_graph().unwrap();
    let meta2 = branch_store::read_branch_meta(&snap2, "whatif-sc")
        .unwrap()
        .unwrap();
    assert_eq!(meta2.name, "whatif-sc");
    drop(snap2);
    let rt_mgr2 = Arc::new(LoRuntimeManager::new());
    let rt2 = rt_mgr2.resolve("default", 2).unwrap();
    let resolver2 = rena_lo_evolve::runtime::DatasetRefResolver {
        dataset: ds2.as_ref(),
        runtime: &rt2,
        dataset_incarnation: 2,
        default_cursor: 0,
    };
    let view2 = resolver2
        .resolve_read(
            "default",
            &LoRef::Branch {
                name: "whatif-sc".into(),
                head: None,
            },
            None,
            None,
            None,
        )
        .unwrap();
    let clock2 = clock::read_hybrid_clock(view2.as_ref(), "day");
    assert_eq!(clock2.sim_time, 2.0);
    assert!(clock2.tick >= 1);
}

#[test]
fn evo_l1_005_branch_base_isolation_drift_409_and_depth_limit() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
    let ep = Arc::new(SchemaEpochService::new());
    ep.publish_epoch_with_options(
        ds.as_ref(),
        1,
        "default",
        b"@prefix ex: <https://example.org/sc#> .\nex:W1 a ex:Warehouse .",
        RdfFormat::Turtle,
        false,
        Some(0),
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
            NamedNode::new("https://example.org/sc#stock"),
            clock::double_lit(500.0),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let rt_mgr = Arc::new(LoRuntimeManager::new());
    let rt = rt_mgr.resolve("default", 1).unwrap();
    let b1 = refs_ops::fork_ref(
        &ds,
        1,
        "default",
        &rt,
        &ep,
        ForkRequest {
            kind: RefKindTag::Branch,
            name: Some("b1".into()),
            base_ref: LoRef::Canonical { generations: None },
            ttl_ms: None,
            persistent: true,
            initial_adds: vec![],
            initial_deletes: vec![],
        },
        None,
    )
    .unwrap();

    // Advance canonical concurrently from 500.0 -> 520.0.
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
            NamedNode::new("https://example.org/sc#stock"),
            clock::double_lit(500.0),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
            NamedNode::new("https://example.org/sc#stock"),
            clock::double_lit(520.0),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    // Live pinned branch b1 MUST still observe pinned base 500.0, not 520.0.
    let resolver = rena_lo_evolve::runtime::DatasetRefResolver {
        dataset: ds.as_ref(),
        runtime: &rt,
        dataset_incarnation: 1,
        default_cursor: 0,
    };
    let view_b1 = resolver
        .resolve_read("default", &b1.reference, None, None, None)
        .unwrap();
    let mut b1_stocks = Vec::new();
    view_b1.visit_merged_quads(
        Some(&Term::NamedNode(NamedNode::new(
            "https://example.org/sc#W1",
        ))),
        Some(&NamedNode::new("https://example.org/sc#stock")),
        None,
        false,
        &mut |q| {
            if let Some(v) = clock::parse_f64_term(&q.o) {
                b1_stocks.push(v);
            }
            true
        },
    );
    assert_eq!(
        b1_stocks,
        vec![500.0],
        "pinned branch must remain isolated from canonical 500 -> 520"
    );
    drop(view_b1);

    // Evolving b1 while pin is live succeeds cleanly.
    let svc = LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(Arc::clone(&ep))),
        Arc::new(RowSecurityEngine::new()),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        Arc::clone(&rt_mgr),
    );
    let evo_req = EvolveRequestDto {
        target_ref: Some(LoRef::Branch {
            name: "b1".into(),
            head: None,
        }),
        initial_adds: vec![],
        initial_deletes: vec![],
        schedule_events: vec![],
        horizon: default_horizon("rena.solver.discrete_event.v1", 0.0),
        dry_run: false,
        cas: None,
        idempotency_key: None,
        emit_prediction_receipts_for: vec![],
    };
    svc.execute_evolve(
        ds.as_ref(),
        1,
        "default",
        &admin_caller(),
        true,
        &evo_req,
        None,
    )
    .expect("pinned branch evolve succeeds");

    // Raise branch quota above 16 so the nested parent_branch depth > 16 guard is exercised.
    let mut quota = rt.quota_snapshot().unwrap();
    quota.max_active_branches = 32;
    quota.max_total_transient_refs = 64;
    rt.set_quota(quota).unwrap();

    // Parent branch chain depth > 16 must be rejected with branch_depth_exceeded.
    let mut parent = LoRef::Branch {
        name: "b1".into(),
        head: None,
    };
    let mut hit_depth_err = false;
    for i in 2..=18 {
        match refs_ops::fork_ref(
            &ds,
            1,
            "default",
            &rt,
            &ep,
            ForkRequest {
                kind: RefKindTag::Branch,
                name: Some(format!("b{i}")),
                base_ref: parent.clone(),
                ttl_ms: None,
                persistent: true,
                initial_adds: vec![],
                initial_deletes: vec![],
            },
            None,
        ) {
            Ok(s) => {
                parent = LoRef::Branch {
                    name: s.id,
                    head: None,
                }
            }
            Err(err) => {
                assert!(
                    format!("{err:?}").contains("branch_depth_exceeded"),
                    "unexpected error: {err:?}"
                );
                hit_depth_err = true;
                break;
            }
        }
    }
    assert!(
        hit_depth_err,
        "depth > 16 branch chain must fail with branch_depth_exceeded"
    );

    drop(svc);
    drop(rt);
    drop(rt_mgr);
    drop(ds);

    // Cold reopen drops in-memory SnapshotTicket pin -> committing to drifted b1 MUST yield 409 branch_base_drifted.
    let ds2 = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
    let ep2 = Arc::new(SchemaEpochService::new());
    let rt_mgr2 = Arc::new(LoRuntimeManager::new());
    let svc2 = LoEvolveService::new(
        Arc::clone(&ep2),
        Arc::new(LoAwakenService::new(Arc::clone(&ep2))),
        Arc::new(RowSecurityEngine::new()),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        rt_mgr2,
    );
    let err = svc2
        .execute_evolve(
            ds2.as_ref(),
            2,
            "default",
            &admin_caller(),
            true,
            &evo_req,
            None,
        )
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("branch_base_drifted"),
        "expected branch_base_drifted after cold reopen, got {err:?}"
    );
}

#[test]
fn evo_l1_006_delay3_hop_continuity_dto_clean_and_rls_hidden() {
    let ds = Arc::new(MemoryDataset::new(1));
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        Term::NamedNode(NamedNode::new("https://example.org/sc#Warehouse")),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
        NamedNode::new("https://example.org/sc#inventoryStock"),
        clock::double_lit(100.0),
    ))
    .unwrap();
    tx.commit().unwrap();

    let ep = Arc::new(SchemaEpochService::new());
    let rls = Arc::new(RowSecurityEngine::new());
    let rt_mgr = Arc::new(LoRuntimeManager::new());
    let svc = LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(Arc::clone(&ep))),
        Arc::clone(&rls),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        rt_mgr,
    );
    let mech = json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "delay3-continuity-check",
        "dimensions": {
            "base": ["kg", "day"],
            "conversions": [],
            "property_units": { "https://example.org/sc#inventoryStock": "kg" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.1, "horizon_days": 5.0 },
        "flow_templates": [{
            "id": "delayed_in",
            "description": "3rd-order Erlang delayed inflow",
            "match": { "entity_type": "https://example.org/sc#Warehouse", "var": "w" },
            "inflow": { "target": "w", "stock": "https://example.org/sc#inventoryStock" },
            "rate_expression": "delay3(10.0[kg/day], 3.0, 0.0[kg/day])",
            "rate_unit": "kg/day"
        }],
        "threshold_rules": [],
        "action_schemas": [],
        "stock_boundaries": [{
            "entity_type": "https://example.org/sc#Warehouse",
            "stock": "https://example.org/sc#inventoryStock",
            "min": 0.0,
            "max": 10000.0,
            "kind": "strict_invariant"
        }],
        "anchors": []
    });
    let ttl = format!(
        "@prefix lo-sys: <urn:rena:lo:sys#> .\n<urn:rena:lo:mech> lo-sys:mechanismsJson \"{}\" .",
        turtle_str_escape(&mech.to_string())
    );
    ep.publish_epoch_with_options(
        ds.as_ref(),
        1,
        "default",
        ttl.as_bytes(),
        RdfFormat::Turtle,
        false,
        Some(0),
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .expect("publish epoch");

    let stock_key = "https://example.org/sc#W1|https://example.org/sc#inventoryStock";
    let uninterrupted = svc
        .execute_evolve(
            ds.as_ref(),
            1,
            "default",
            &admin_caller(),
            true,
            &EvolveRequestDto {
                target_ref: Some(LoRef::Canonical { generations: None }),
                initial_adds: vec![],
                initial_deletes: vec![],
                schedule_events: vec![],
                horizon: default_horizon("rena.solver.ode_rk45.v1", 2.0),
                dry_run: true,
                cas: None,
                idempotency_key: None,
                emit_prediction_receipts_for: vec![],
            },
            None,
        )
        .unwrap();
    let mut split_h = default_horizon("rena.solver.ode_rk45.v1", 2.0);
    split_h.comm_dt = Some(1.0);
    let split = svc
        .execute_evolve(
            ds.as_ref(),
            1,
            "default",
            &admin_caller(),
            true,
            &EvolveRequestDto {
                target_ref: Some(LoRef::Canonical { generations: None }),
                initial_adds: vec![],
                initial_deletes: vec![],
                schedule_events: vec![],
                horizon: split_h,
                dry_run: false,
                cas: None,
                idempotency_key: None,
                emit_prediction_receipts_for: vec![],
            },
            None,
        )
        .unwrap();
    let s_unint = uninterrupted.tracked_stocks_final[stock_key];
    let s_split = split.tracked_stocks_final[stock_key];
    assert!(
        (s_unint - s_split).abs() < 1e-6,
        "delay3 split-hop drift: uninterrupted={s_unint} split={s_split}"
    );
    for resp in [&uninterrupted, &split] {
        assert!(
            resp.tracked_stocks_final
                .keys()
                .all(|k| !k.starts_with("urn:rena:sys:delay:")),
            "internal delay stage leaked into tracked_stocks_final: {:?}",
            resp.tracked_stocks_final.keys().collect::<Vec<_>>()
        );
    }

    // Confirm delay stage triples are persisted physically in default graph for cross-call replay.
    let snap = ds.default_graph().unwrap();
    let raw_delay_count = snap
        .quads(
            None,
            Some(&NamedNode::new("urn:rena:sys:delay:level")),
            None,
        )
        .count();
    assert!(raw_delay_count >= 3, "expected 3 persisted delay3 stages");
    drop(snap);

    // Enable RLS marking policy and verify non-admin SPARQL hides internal delay stage triples.
    rls.put_markings_policy(
        ds.as_ref(),
        1,
        "default",
        &rena_lo_spi::rls::MarkingsPutRequestDto {
            marking_policy_enabled: true,
            default_required_marking: None,
            rules: vec![],
            expected_generation: None,
        },
        &rena_lo_spi::CasTarget::default(),
        None,
    )
    .expect("enable marking policy");
    let reader = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "reader".into(),
        tier: RlsPrincipalTier::RestrictedCaller,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    };
    let q_res = rls
        .execute_ref_sparql_query(
            ds.as_ref(),
            1,
            "default",
            &LoRef::Canonical { generations: None },
            None,
            "SELECT ?s ?p ?o WHERE { ?s ?p ?o FILTER(STRSTARTS(STR(?s), \"urn:rena:sys:delay:\") || STR(?p) = \"urn:rena:sys:delay:level\") }",
            &reader,
        )
        .expect("rls sparql query");
    assert_eq!(
        q_res["results"]["bindings"].as_array().unwrap().len(),
        0,
        "RLS must hide internal delay stage triples from restricted callers: {q_res}"
    );
}
