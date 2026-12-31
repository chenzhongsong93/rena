// 覆盖:§causal-execution#RENA-CE-L2-05 LED-L1-001..004 (T-08)
//! `urn:rena:lo:ledger` S1–S5 持久化、$O(E)$ 线性空间、读端 `64` 熔断、多 Ref 隔离、冷重启无损恢复与 `evolve` 严格校验测试。

use rena_lo_engine::{LoAwakenService, RowSecurityEngine, SchemaEpochService};
use rena_lo_evolve::runtime::LoRuntimeManager;
use rena_lo_evolve::{LoEvolveService, SolverRegistry};
use rena_lo_spi::{
    AuthorityMode, EvolveRequestDto, HybridHorizonSpec, LoError, LoRef, LoWriteGate,
    ObservationExpectation, ReceiptInputDto, RecordReceiptRequestDto, ScheduledActionPayload,
    UnifiedScheduledEvent, LO_LEDGER_GRAPH,
};
use rena_lo_verify::{
    evaluate_proposition, AndOrDerivationEdge, AssumptionAtom, EpistemicVerdictStatus,
    FactoredEvalBudget, MechanismRecord, NogoodSet,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{
    Dataset, DiskDataset, Graph, MemoryDataset, PrincipalMarkings, RlsPrincipalTier, WriteTx,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::TempDir;

const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";

fn make_evolve_svc() -> LoEvolveService {
    let ep = Arc::new(SchemaEpochService::new());
    ep.boot_self_check().expect("boot self check");
    let awk = Arc::new(LoAwakenService::new(Arc::clone(&ep)));
    let rls = Arc::new(RowSecurityEngine::new());
    let reg = Arc::new(SolverRegistry::with_builtin_deterministic_solvers().expect("solvers"));
    let rt = Arc::new(LoRuntimeManager::new());
    LoEvolveService::new(ep, awk, rls, reg, rt)
}

fn admin_caller() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    }
}

fn default_horizon() -> HybridHorizonSpec {
    HybridHorizonSpec {
        advance_sim_time: 1.0,
        max_ticks: 64,
        comm_dt: None,
        ode_solver_id: "rena.solver.ode_rk45.v1".into(),
        integration_dt: 0.05,
        root_tol: 1e-9,
        max_substeps: 10_000,
        max_hybrid_hops: 128,
        tie_break: Default::default(),
    }
}

#[test]
fn wp4_neg_06_disk_20_pairs_linear_space_budget_64_and_cold_restart_recovery() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("ledger_s1_s5");
    let gate = LoWriteGate::default();
    let svc = make_evolve_svc();
    let admin = admin_caller();

    let mut assumptions = Vec::new();
    let mut edges = Vec::new();
    // k = 20 对独立二选一假设（理论环境 2^20 = 1,048,576）
    for i in 0..20 {
        let a = format!("a_{i}_L");
        let b = format!("a_{i}_R");
        assumptions.push(AssumptionAtom {
            id: a.clone(),
            source: "telemetry".into(),
            mechanism_id: Some("M_ocean_v1".into()),
            created_at_cursor: i as u64,
        });
        assumptions.push(AssumptionAtom {
            id: b.clone(),
            source: "telemetry".into(),
            mechanism_id: Some("M_ocean_v1".into()),
            created_at_cursor: i as u64,
        });
        let target = format!("stage_{i}");
        let prev = if i == 0 {
            vec!["root_fact".to_string()]
        } else {
            vec![format!("stage_{}", i - 1)]
        };
        edges.push(AndOrDerivationEdge {
            edge_id: format!("e_{i}_L"),
            target_prop: target.clone(),
            mechanism_id: Some("M_ocean_v1".into()),
            required_props: prev.clone(),
            required_assumptions: BTreeSet::from([a]),
            negated_props: Vec::new(),
            negation_closed: true,
        });
        edges.push(AndOrDerivationEdge {
            edge_id: format!("e_{i}_R"),
            target_prop: target,
            mechanism_id: Some("M_ocean_v1".into()),
            required_props: prev,
            required_assumptions: BTreeSet::from([b]),
            negated_props: Vec::new(),
            negation_closed: true,
        });
    }

    let mechs = vec![
        MechanismRecord {
            mechanism_id: "M_ocean_v1".into(),
            version: "1.0.0".into(),
            valid_from_cursor: 0,
            description: "standard delay3".into(),
            active: true,
        },
        MechanismRecord {
            mechanism_id: "M_ocean_v2".into(),
            version: "2.0.0".into(),
            valid_from_cursor: 0,
            description: "congestion delay3".into(),
            active: true,
        },
    ];
    let nogoods = vec![NogoodSet {
        id: "ng_01".into(),
        assumptions: BTreeSet::from(["a_0_L".into(), "a_0_R".into()]),
        reason: "mutually exclusive".into(),
    }];

    let (quad_count_before, reifier_seen, gen_after) = {
        let ds = DiskDataset::open(&db_path, 1).expect("open disk dataset");
        let inc = (&ds as *const DiskDataset) as usize;
        let mut g = svc
            .ledger_store
            .append_structure_batch(
                &ds,
                &gate,
                inc,
                "default",
                "canonical",
                &["root_fact".to_string()],
                &mechs,
                &assumptions,
                &edges,
                &nogoods,
            )
            .expect("append structure");
        for i in 0..5 {
            let r = svc
                .ledger_store
                .record_receipt(
                    &ds,
                    &gate,
                    inc,
                    "default",
                    &svc.rls_engine,
                    &admin,
                    &RecordReceiptRequestDto {
                        target_ref: Some("canonical".into()),
                        cas_ledger_generation: Some(g),
                        receipt: ReceiptInputDto {
                            receipt_id: format!("rcpt_{i}"),
                            target_subject_iri: format!("https://example.org/sc#Ship{i}"),
                            mechanism_id: Some("M_ocean_v1".into()),
                            expectation: ObservationExpectation::NumericBandMicros {
                                predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                                target_micros: 98_000_000,
                                tolerance_micros: 3_000_000,
                                unit_iri: "https://example.org/unit#Pallet".into(),
                            },
                            dependent_assumptions: vec!["a_0_L".into()],
                            due_at_cursor: 10 + i,
                            recorded_at_cursor: Some(i),
                            closure_complete: Some(true),
                        },
                    },
                    None,
                )
                .expect("record receipt");
            g = r.ledger_generation;
        }
        let snap = ds.default_graph().expect("snap");
        let lg = NamedNode::new(LO_LEDGER_GRAPH);
        let all_quads: Vec<_> = snap.quads_in_graph(&lg, None, None, None).collect();
        let has_reifier = all_quads
            .iter()
            .any(|q| q.p.0 == RDF_REIFIES && matches!(q.o, Term::Triple(_)));
        (all_quads.len(), has_reifier, g)
    };

    assert!(
        quad_count_before < 600,
        "expected O(E) linear space < 600 quads for 2^20 env pairs, got {quad_count_before}"
    );
    assert!(
        reifier_seen,
        "prediction receipts must persist native RDF 1.2 rdf:reifies <<(s p o)>>"
    );

    // 冷重启 DiskDataset 并用全新空缓存 LedgerRdfStore 验证无损还原（S1/S3/S4）
    let ds_reopened = DiskDataset::open(&db_path, 1).expect("reopen disk dataset");
    let inc2 = (&ds_reopened as *const DiskDataset) as usize;
    let svc2 = make_evolve_svc();
    let q_resp = svc2
        .ledger_store
        .query_ledger(
            &ds_reopened,
            inc2,
            "default",
            &svc2.rls_engine,
            &admin,
            "canonical",
            true,
            true,
        )
        .expect("query after cold restart");
    assert_eq!(q_resp.ledger_generation, gen_after);
    assert_eq!(q_resp.mechanism_count, 2);
    assert_eq!(q_resp.assumption_count, 40);
    assert_eq!(q_resp.edge_count, 40);
    assert_eq!(q_resp.nogood_count, 1);
    assert_eq!(q_resp.verified_fact_count, 1);
    assert_eq!(q_resp.receipts.len(), 5);

    // 读端乘积上限 64 确定性熔断返 TruncatedBudget（绝不在写事务展开 2^20）
    let ledger = svc2
        .ledger_store
        .load_verify_ledger(
            &ds_reopened,
            inc2,
            "default",
            "canonical",
            AuthorityMode::Rena,
        )
        .expect("load verify ledger");
    let eval = evaluate_proposition(&ledger, "stage_19", &FactoredEvalBudget::default());
    assert!(
        matches!(eval.verdict, EpistemicVerdictStatus::TruncatedBudget { .. }),
        "expected TruncatedBudget at 64 min-env cap, got {:?}",
        eval.verdict
    );
}

#[test]
fn led_l1_002_003_004_s2_multi_ref_isolation_cas_and_evolve_strict_checks() {
    let svc = make_evolve_svc();
    let ds_a = MemoryDataset::new(1);
    let ds_b = MemoryDataset::new(2);
    let gate = LoWriteGate::default();
    let admin = admin_caller();

    // 悬空机制/假设引用硬拒 400
    let bad_assump = svc
        .ledger_store
        .append_structure_batch(
            &ds_a,
            &gate,
            10,
            "ds_a",
            "canonical",
            &[],
            &[],
            &[AssumptionAtom {
                id: "orphan_a".into(),
                source: "sensor".into(),
                mechanism_id: Some("missing_mech".into()),
                created_at_cursor: 0,
            }],
            &[],
            &[],
        )
        .unwrap_err();
    assert!(
        matches!(bad_assump, LoError::BadRequest { ref code, .. } if code == "unknown_mechanism_ref")
    );

    let bad_nogood = svc
        .ledger_store
        .append_structure_batch(
            &ds_a,
            &gate,
            10,
            "ds_a",
            "canonical",
            &[],
            &[],
            &[],
            &[],
            &[NogoodSet {
                id: "bad_ng".into(),
                assumptions: BTreeSet::from(["missing_a".into()]),
                reason: "dangling".into(),
            }],
        )
        .unwrap_err();
    assert!(
        matches!(bad_nogood, LoError::BadRequest { ref code, .. } if code == "unknown_assumption_ref")
    );

    // 缺失 CAS 返 428
    let err_428 = svc
        .ledger_store
        .record_receipt(
            &ds_a,
            &gate,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: None,
                receipt: ReceiptInputDto {
                    receipt_id: "r1".into(),
                    target_subject_iri: "https://example.org/sc#WhEast".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#stock".into(),
                        target_micros: 100_000_000,
                        tolerance_micros: 1_000_000,
                        unit_iri: "https://example.org/unit#Ton".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 2,
                    recorded_at_cursor: Some(0),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(err_428, LoError::PreconditionRequired(_)));

    let ok = svc
        .ledger_store
        .record_receipt(
            &ds_a,
            &gate,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r1".into(),
                    target_subject_iri: "https://example.org/sc#WhEast".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#stock".into(),
                        target_micros: 100_000_000,
                        tolerance_micros: 1_000_000,
                        unit_iri: "https://example.org/unit#Ton".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 2,
                    recorded_at_cursor: Some(0),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .expect("record r1 in ds_a canonical");
    assert_eq!(ok.ledger_generation, 1);

    // 多 Ref 隔离：同 Dataset 内 branch:sim1 使用独立账本世代 CAS=0，且不与 canonical 的 r1 冲突、不污染缓存
    let ok_branch = svc
        .ledger_store
        .record_receipt(
            &ds_a,
            &gate,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            &RecordReceiptRequestDto {
                target_ref: Some("branch:sim1".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r1".into(),
                    target_subject_iri: "https://example.org/sc#WhBranch".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#stock".into(),
                        target_micros: 77_000_000,
                        tolerance_micros: 1_000_000,
                        unit_iri: "https://example.org/unit#Ton".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 5,
                    recorded_at_cursor: Some(1),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .expect("record r1 in ds_a branch:sim1");
    assert_eq!(ok_branch.ledger_generation, 1);

    let q_canon = svc
        .ledger_store
        .query_ledger(
            &ds_a,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            "canonical",
            true,
            true,
        )
        .expect("query canonical");
    assert_eq!(q_canon.receipts.len(), 1);
    assert_eq!(
        q_canon.receipts[0].target_subject_iri,
        "https://example.org/sc#WhEast"
    );

    let q_branch = svc
        .ledger_store
        .query_ledger(
            &ds_a,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            "branch:sim1",
            true,
            true,
        )
        .expect("query branch:sim1");
    assert_eq!(q_branch.receipts.len(), 1);
    assert_eq!(
        q_branch.receipts[0].target_subject_iri,
        "https://example.org/sc#WhBranch"
    );

    // S2：ds_b 同名回执互不冲突
    let ok_b = svc
        .ledger_store
        .record_receipt(
            &ds_b,
            &gate,
            20,
            "ds_b",
            &svc.rls_engine,
            &admin,
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r1".into(),
                    target_subject_iri: "https://example.org/sc#WhSouth".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#stock".into(),
                        target_micros: 50_000_000,
                        tolerance_micros: 1_000_000,
                        unit_iri: "https://example.org/unit#Ton".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 2,
                    recorded_at_cursor: Some(0),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .expect("record r1 in ds_b");
    assert_eq!(ok_b.ledger_generation, 1);

    // 过期 CAS 返 409
    let err_409 = svc
        .ledger_store
        .record_receipt(
            &ds_a,
            &gate,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r2".into(),
                    target_subject_iri: "https://example.org/sc#WhEast".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#stock".into(),
                        target_micros: 90_000_000,
                        tolerance_micros: 1_000_000,
                        unit_iri: "https://example.org/unit#Ton".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 3,
                    recorded_at_cursor: Some(1),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err_409, LoError::Structured { status: 409, ref code, .. } if code == "ledger_cas_conflict")
    );

    // S3 evict_dataset 后仍从持久图准确重建
    svc.ledger_store.evict_dataset("ds_a");
    let reloaded = svc
        .ledger_store
        .query_ledger(
            &ds_a,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            "canonical",
            true,
            true,
        )
        .expect("reload after evict");
    assert_eq!(reloaded.receipts.len(), 1);

    // Non-finite AdjustScalarStock delta 拒单 400 non_finite_delta
    for bad in [f64::NAN, f64::INFINITY] {
        let nf = svc
            .execute_evolve(
                &ds_a,
                10,
                "ds_a",
                &admin,
                true,
                &EvolveRequestDto {
                    target_ref: Some(LoRef::Canonical { generations: None }),
                    initial_adds: Vec::new(),
                    initial_deletes: Vec::new(),
                    schedule_events: vec![UnifiedScheduledEvent {
                        event_id: "bad_nf".into(),
                        due_sim_time: Some(0.5),
                        due_tick: None,
                        priority: 1,
                        payload: ScheduledActionPayload::AdjustScalarStock {
                            entity_iri: "https://example.org/sc#WhEast".into(),
                            property_iri: "https://example.org/sc#stock".into(),
                            delta: bad,
                            unit: None,
                            clamp_zero_with_shortfall_prop: None,
                        },
                        cancelled: false,
                    }],
                    horizon: default_horizon(),
                    dry_run: true,
                    cas: None,
                    idempotency_key: None,
                    emit_prediction_receipts_for: Vec::new(),
                },
                None,
            )
            .unwrap_err();
        assert!(
            matches!(nf, LoError::BadRequest { ref code, .. } if code == "non_finite_delta"),
            "expected non_finite_delta for {bad}, got {nf:?}"
        );
    }

    // 缺失 tracked stock 目标时 emit_prediction_receipts_for 拒单 400 missing_tracked_stock（严禁伪造 0）
    let miss_stock = svc
        .execute_evolve(
            &ds_a,
            10,
            "ds_a",
            &admin,
            true,
            &EvolveRequestDto {
                target_ref: Some(LoRef::Canonical { generations: None }),
                initial_adds: Vec::new(),
                initial_deletes: Vec::new(),
                schedule_events: Vec::new(),
                horizon: default_horizon(),
                dry_run: false,
                cas: None,
                idempotency_key: None,
                emit_prediction_receipts_for: vec!["https://example.org/sc#GhostNoStock".into()],
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(miss_stock, LoError::BadRequest { ref code, .. } if code == "missing_tracked_stock"),
        "expected missing_tracked_stock, got {miss_stock:?}"
    );

    let stock_ev = UnifiedScheduledEvent {
        event_id: "restock_east".into(),
        due_sim_time: Some(0.5),
        due_tick: None,
        priority: 1,
        payload: ScheduledActionPayload::AdjustScalarStock {
            entity_iri: "https://example.org/sc#WhEast".into(),
            property_iri: "https://example.org/sc#stock".into(),
            delta: 5.0,
            unit: None,
            clamp_zero_with_shortfall_prop: None,
        },
        cancelled: false,
    };
    {
        let mut tx = ds_a.begin_write().expect("seed stock tx");
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#WhEast")),
            NamedNode::new("https://example.org/sc#stock"),
            Term::Literal(Literal {
                lexical: "100.0".into(),
                datatype: Some(NamedNode::new(XSD_DOUBLE)),
                lang: None,
                dir: None,
            }),
        ))
        .expect("insert stock");
        tx.commit().expect("commit stock");
    }

    // execute_evolve dry_run=true 零写；dry_run=false 同事务签发真实存量预测回执
    let dry = svc
        .execute_evolve(
            &ds_a,
            10,
            "ds_a",
            &admin,
            true,
            &EvolveRequestDto {
                target_ref: Some(LoRef::Canonical { generations: None }),
                initial_adds: Vec::new(),
                initial_deletes: Vec::new(),
                schedule_events: vec![stock_ev.clone()],
                horizon: default_horizon(),
                dry_run: true,
                cas: None,
                idempotency_key: None,
                emit_prediction_receipts_for: vec!["https://example.org/sc#WhEast".into()],
            },
            None,
        )
        .expect("dry run evolve");
    assert!(!dry.committed);
    assert!(dry.prediction_receipt_ids.is_empty());

    let committed = svc
        .execute_evolve(
            &ds_a,
            10,
            "ds_a",
            &admin,
            true,
            &EvolveRequestDto {
                target_ref: Some(LoRef::Canonical { generations: None }),
                initial_adds: Vec::new(),
                initial_deletes: Vec::new(),
                schedule_events: vec![stock_ev],
                horizon: default_horizon(),
                dry_run: false,
                cas: None,
                idempotency_key: None,
                emit_prediction_receipts_for: vec!["https://example.org/sc#WhEast".into()],
            },
            None,
        )
        .expect("commit evolve with receipt emission");
    assert_eq!(committed.prediction_receipt_ids.len(), 1);
    let after_evo = svc
        .ledger_store
        .query_ledger(
            &ds_a,
            10,
            "ds_a",
            &svc.rls_engine,
            &admin,
            "canonical",
            true,
            true,
        )
        .expect("query after evolve receipt");
    assert_eq!(after_evo.receipts.len(), 2);
    let emitted = after_evo
        .receipts
        .iter()
        .find(|r| r.receipt_id == committed.prediction_receipt_ids[0])
        .expect("emitted receipt present");
    assert!(matches!(
        emitted.expectation,
        ObservationExpectation::NumericBandMicros {
            target_micros: 105_000_000,
            ..
        }
    ));
}
