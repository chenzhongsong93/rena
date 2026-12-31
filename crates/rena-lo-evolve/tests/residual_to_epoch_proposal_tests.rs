// 覆盖:§causal-execution#RENA-CE-L2-06 EPC-INT-001..005 (T-09)
//! Quine–Duhem 观测残差对账、零后门反事实双纪元留出验证、真实 `CertifiedInK` 纤维证成、
//! `SRL 1.2` 抗自证防火墙、`ExplicitDeny ≻ Allow`、非回溯 `validFrom`、同提案/双提案并发争抢与冷重启回归测试。

use rena_lo_engine::{
    eval_lo_rules, LoAwakenService, Op2EvalInput, RowSecurityEngine, SchemaEpochService,
    SchemaLoadOptions,
};
use rena_lo_evolve::runtime::LoRuntimeManager;
use rena_lo_evolve::{LoEvolveService, SolverRegistry};
use rena_lo_ledger::{
    decode_ledger_state_from_quads, filter_quads_prefix_cursor, read_live_cursor_watermark,
};
use rena_lo_spi::rls::{MarkingRuleDto, MarkingTargetDto, MarkingsPutRequestDto};
use rena_lo_spi::{
    AblationSpec, ApproveEpochProposalRequestDto, AuthorityMode, CasTarget, EpochProposalStatus,
    JsonTerm, LoError, LoWriteGate, ObservationExpectation, ProposalCapabilityReqDto,
    ReceiptInputDto, ReconcileLedgerRequestDto, RecordReceiptRequestDto, ResidualAttributionKind,
    SubmitEpochProposalRequestDto, ValidateHoldoutRequestDto, LO_FEED_GRAPH, LO_LEDGER_GRAPH,
    LO_SYS_FACT_CURSOR, LO_SYS_FEED_CURSOR, LO_SYS_OBSERVED_VALUE_MICROS, RMETA_CURSOR,
};
use rena_lo_verify::{
    AssumptionAtom, ChallengeNullKind, ChallengeWorld, FrozenChallengeFamily, HostObserverSpec,
    MechanismRecord, NogoodSet, ScopeCoverageCredential,
};
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{
    Dataset, DiskDataset, Graph, MemoryDataset, PrincipalMarkings, RlsPrincipalTier, WriteTx,
};
use rena_world_kernel::auth_lattice::{AuthLatticeVerb, PrincipalAuthCapabilities};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_NON_NEG_INT: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";

const BASE_SCHEMA: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix sc:    <https://example.org/sc#> .

sc:BaseRules a rmeta:RuleSet ;
    rmeta:prologue "PREFIX sc: <https://example.org/sc#>" .

sc:RuleOceanV1 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 0 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?x } WHERE { ?s sc:nominalArrival ?x }" .

sc:RuleTierV1 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 0 ;
    rmeta:srl "RULE { ?s sc:tier ?t } WHERE { ?s sc:baseTier ?t }" .

sc:BaseShape a sh:NodeShape ;
    rmeta:validFrom 0 ;
    sh:targetSubjectsOf sc:arrivalMicros .
"#;

const PATCH_V2: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .

sc:RuleOceanV2 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleOceanV1 ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?y } WHERE { ?s sc:congestedArrival ?y }" .
"#;

const PATCH_V2_ALT: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .

sc:RuleOceanV2Alt a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleOceanV1 ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?y } WHERE { ?s sc:altArrival ?y }" .
"#;

const PATCH_NO_OP: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .

sc:RuleNoop a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:unusedPred ?y } WHERE { ?s sc:nonexistent ?y }" .
"#;

const PATCH_BAD_SHACL: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix sc:    <https://example.org/sc#> .

sc:RuleOceanV2Bad a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleOceanV1 ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?y } WHERE { ?s sc:congestedArrival ?y }" .

sc:ArrivalShapeV2 a sh:NodeShape ;
    rmeta:validFrom 5 ;
    sh:targetSubjectsOf sc:arrivalMicros ;
    sh:property [
        sh:path sc:arrivalMicros ;
        sh:minInclusive 90000000
    ] .
"#;

const PATCH_EXACT_TERM: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .

sc:RuleTierV2 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleTierV1 ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:tier ?t } WHERE { ?s sc:actualTier ?t }" .
"#;

fn make_svc() -> LoEvolveService {
    let ep = Arc::new(SchemaEpochService::new());
    ep.boot_self_check().expect("boot");
    let awk = Arc::new(LoAwakenService::new(Arc::clone(&ep)));
    let rls = Arc::new(RowSecurityEngine::new());
    let reg = Arc::new(SolverRegistry::with_builtin_deterministic_solvers().expect("solvers"));
    let rt = Arc::new(LoRuntimeManager::new());
    LoEvolveService::new(ep, awk, rls, reg, rt)
}

fn admin() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin_1".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::from(["domain:supply_chain".into()]),
        deny_markings: BTreeSet::new(),
    }
}

fn author() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "author_1".into(),
        tier: RlsPrincipalTier::HumanAuthor,
        allow_markings: BTreeSet::from(["domain:supply_chain".into()]),
        deny_markings: BTreeSet::new(),
    }
}

fn agent() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "agent_1".into(),
        tier: RlsPrincipalTier::RestrictedCaller,
        allow_markings: BTreeSet::from(["domain:supply_chain".into()]),
        deny_markings: BTreeSet::new(),
    }
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INT)),
        lang: None,
        dir: None,
    })
}

fn cursor_lit(v: u64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_NON_NEG_INT)),
        lang: None,
        dir: None,
    })
}

fn epoch_graph_digest<D: Dataset>(ds: &D, epoch: u64) -> String {
    let snap = ds.default_graph().unwrap();
    let g = NamedNode::new(rena_lo_spi::schema_epoch_graph_iri(epoch));
    let mut lines: Vec<String> = snap
        .quads_in_graph(&g, None, None, None)
        .map(|q| format!("{q:?}"))
        .collect();
    lines.sort();
    format!("{:x}", Sha256::digest(lines.join("\n").as_bytes()))
}

fn seed_business_facts<D: Dataset>(ds: &D) {
    let mut tx = ds.begin_write().expect("begin seed tx");
    let rows = [
        ("train_0", 1u64, 98_000_000i64, 71_000_000i64, 71_500_000i64),
        ("hold_1", 2u64, 98_000_000i64, 72_000_000i64, 71_000_000i64),
        ("hold_2", 3u64, 98_000_000i64, 71_000_000i64, 71_000_000i64),
    ];
    for (name, c, nom, cong, alt) in rows {
        let subj = Term::NamedNode(NamedNode::new(format!("https://example.org/sc#{name}")));
        tx.insert(&Quad::triple(
            subj.clone(),
            NamedNode::new(RMETA_CURSOR),
            cursor_lit(c),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            subj.clone(),
            NamedNode::new("https://example.org/sc#nominalArrival"),
            int_lit(nom),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            subj.clone(),
            NamedNode::new("https://example.org/sc#congestedArrival"),
            int_lit(cong),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            subj.clone(),
            NamedNode::new("https://example.org/sc#altArrival"),
            int_lit(alt),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            subj.clone(),
            NamedNode::new("https://example.org/sc#baseTier"),
            rena_lo_ops::str_lit("fast"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            subj,
            NamedNode::new("https://example.org/sc#actualTier"),
            rena_lo_ops::str_lit("slow"),
        ))
        .unwrap();
    }
    tx.commit().expect("commit seed facts");
}

fn setup_base_dataset<D: Dataset + Send + Sync>(
    svc: &LoEvolveService,
    ds: &D,
    gate: &LoWriteGate,
    inc: usize,
) -> (u64, String) {
    svc.epoch_service
        .publish_epoch_with_options(
            ds,
            inc,
            "default",
            BASE_SCHEMA.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Rena),
                ..Default::default()
            },
        )
        .expect("publish epoch 1");
    seed_business_facts(ds);
    let mechs = vec![
        MechanismRecord {
            mechanism_id: "M_ocean_v1".into(),
            version: "1.0.0".into(),
            valid_from_cursor: 0,
            description: "standard".into(),
            active: true,
        },
        MechanismRecord {
            mechanism_id: "M_ocean_v2".into(),
            version: "2.0.0".into(),
            valid_from_cursor: 0,
            description: "congestion".into(),
            active: true,
        },
    ];
    let assumps = vec![
        AssumptionAtom {
            id: "a_L".into(),
            source: "sensor".into(),
            mechanism_id: Some("M_ocean_v1".into()),
            created_at_cursor: 0,
        },
        AssumptionAtom {
            id: "a_R".into(),
            source: "sensor".into(),
            mechanism_id: Some("M_ocean_v1".into()),
            created_at_cursor: 0,
        },
    ];
    let nogoods = vec![NogoodSet {
        id: "ng_pair".into(),
        assumptions: BTreeSet::from(["a_L".into(), "a_R".into()]),
        reason: "mutually exclusive pair".into(),
    }];
    let mut cur_g = svc
        .ledger_store
        .append_structure_batch(
            ds,
            gate,
            inc,
            "default",
            "canonical",
            &["fact_0".into()],
            &mechs,
            &assumps,
            &[],
            &nogoods,
        )
        .expect("append mechs");
    for (rid, c) in [("train_0", 1), ("hold_1", 2), ("hold_2", 3)] {
        let r = svc
            .ledger_store
            .record_receipt(
                ds,
                gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                &RecordReceiptRequestDto {
                    target_ref: Some("canonical".into()),
                    cas_ledger_generation: Some(cur_g),
                    receipt: ReceiptInputDto {
                        receipt_id: rid.into(),
                        target_subject_iri: format!("https://example.org/sc#{rid}"),
                        mechanism_id: Some("M_ocean_v1".into()),
                        expectation: ObservationExpectation::NumericBandMicros {
                            predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                            target_micros: 98_000_000,
                            tolerance_micros: 3_000_000,
                            unit_iri: "https://example.org/unit#Pallet".into(),
                        },
                        dependent_assumptions: Vec::new(),
                        due_at_cursor: c,
                        recorded_at_cursor: Some(c),
                        closure_complete: Some(true),
                    },
                },
                None,
            )
            .expect("record receipt");
        cur_g = r.ledger_generation;
    }
    let mut res_id = String::new();
    for rid in ["train_0", "hold_1", "hold_2"] {
        let rec = svc
            .ledger_store
            .reconcile_observation(
                ds,
                gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                "canonical",
                &ReconcileLedgerRequestDto {
                    receipt_id: rid.into(),
                    cas_ledger_generation: Some(cur_g),
                    observed_at_cursor: 3,
                    observed_value_micros: Some(71_000_000),
                    observed_term: None,
                    unit_iri: Some("https://example.org/unit#Pallet".into()),
                    candidate_mechanism_ids: vec!["M_ocean_v2".into()],
                    observation_anomaly: false,
                    note: "port delay".into(),
                },
                None,
            )
            .expect("reconcile");
        assert!(!rec.active_epoch_mutated);
        assert!(!rec.verified_facts_mutated);
        assert_eq!(
            rec.attribution_kind,
            Some(ResidualAttributionKind::CompetingMechanismDivergence)
        );
        cur_g = rec.ledger_generation;
        if rid == "train_0" {
            res_id = rec.residual_recorded.unwrap().residual_id;
        }
    }
    (cur_g, res_id)
}

fn valid_fiber_payload() -> serde_json::Value {
    let mut pos_state = BTreeMap::new();
    pos_state.insert("obs".into(), serde_json::json!("a"));
    pos_state.insert("hold_1".into(), serde_json::json!(71_000_000));
    pos_state.insert("hold_2".into(), serde_json::json!(71_000_000));
    let mut neg_state = BTreeMap::new();
    neg_state.insert("obs".into(), serde_json::json!("b"));
    neg_state.insert("hold_1".into(), serde_json::json!(71_000_000));
    neg_state.insert("hold_2".into(), serde_json::json!(71_000_000));
    let family = FrozenChallengeFamily {
        family_version: "v1".into(),
        worlds: vec![
            ChallengeWorld {
                world_id: "w_pos".into(),
                hypothesis_holds: true,
                null_kind: ChallengeNullKind::PositiveTarget,
                latent_state: pos_state,
                satisfies_verified_constraints: true,
            },
            ChallengeWorld {
                world_id: "w_neg".into(),
                hypothesis_holds: false,
                null_kind: ChallengeNullKind::HiddenConfounder,
                latent_state: neg_state,
                satisfies_verified_constraints: true,
            },
        ],
        mandatory_null_kinds: BTreeSet::from([
            ChallengeNullKind::PositiveTarget,
            ChallengeNullKind::HiddenConfounder,
        ]),
    };
    let observer = HostObserverSpec {
        observer_version: "obs-v1".into(),
        authorized_observable_fields: BTreeSet::from([
            "obs".into(),
            "hold_1".into(),
            "hold_2".into(),
        ]),
        acquirable_field_costs: BTreeMap::new(),
    };
    let coverage = ScopeCoverageCredential {
        closure_complete: true,
        covered_sources: BTreeSet::from(["sc".into()]),
        covered_predicates: BTreeSet::from(["https://example.org/sc#arrivalMicros".into()]),
        valid_from_cursor: 0,
        valid_until_cursor: Some(3),
        notes: Vec::new(),
    };
    serde_json::json!({
        "family": family,
        "observer": observer,
        "observed_record": {
            "obs": "a",
            "hold_1": 71_000_000,
            "hold_2": 71_000_000
        },
        "coverage": coverage,
        "candidate_submitted_world_ids": ["w_pos", "w_neg"]
    })
}

#[test]
fn wp4_neg_01_ten_residuals_atms_subset_and_finalized_immutable() {
    let svc = make_svc();
    let ds = MemoryDataset::new(1);
    let gate = LoWriteGate::default();
    let inc = 1usize;
    let (mut g, _) = setup_base_dataset(&svc, &ds, &gate, inc);
    let epoch1_sha = epoch_graph_digest(&ds, 1);

    // 复对账已 deviated 的回执必须返 409 receipt_already_finalized
    let re_rec = svc
        .ledger_store
        .reconcile_observation(
            &ds,
            &gate,
            inc,
            "default",
            &svc.rls_engine,
            &admin(),
            "canonical",
            &ReconcileLedgerRequestDto {
                receipt_id: "hold_1".into(),
                cas_ledger_generation: Some(g),
                observed_at_cursor: 3,
                observed_value_micros: Some(98_000_000),
                observed_term: None,
                unit_iri: Some("https://example.org/unit#Pallet".into()),
                candidate_mechanism_ids: vec![],
                observation_anomaly: false,
                note: "overwrite attempt".into(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(re_rec, LoError::Structured { status: 409, ref code, .. } if code == "receipt_already_finalized")
    );

    // 2 元素 NogoodSet {"a_L", "a_R"}：i=0 仅含 ["a_L"] 不得误判；i=1 含 ["a_L", "a_R"] 才命中 AuxiliaryAssumptionOrSliceGap
    for i in 0..10 {
        let rid = format!("extra_{i}");
        let deps = if i == 0 {
            vec!["a_L".into()]
        } else if i == 1 {
            vec!["a_L".into(), "a_R".into()]
        } else {
            Vec::new()
        };
        let r = svc
            .ledger_store
            .record_receipt(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                &RecordReceiptRequestDto {
                    target_ref: Some("canonical".into()),
                    cas_ledger_generation: Some(g),
                    receipt: ReceiptInputDto {
                        receipt_id: rid.clone(),
                        target_subject_iri: format!("https://example.org/sc#E{i}"),
                        mechanism_id: Some("M_ocean_v1".into()),
                        expectation: ObservationExpectation::NumericBandMicros {
                            predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                            target_micros: 100_000_000,
                            tolerance_micros: 2_000_000,
                            unit_iri: "https://example.org/unit#Pallet".into(),
                        },
                        dependent_assumptions: deps,
                        due_at_cursor: 4,
                        recorded_at_cursor: Some(3),
                        closure_complete: Some(i != 2),
                    },
                },
                None,
            )
            .expect("record extra");
        g = r.ledger_generation;
        if i == 0 {
            let unit_err = svc
                .ledger_store
                .reconcile_observation(
                    &ds,
                    &gate,
                    inc,
                    "default",
                    &svc.rls_engine,
                    &admin(),
                    "canonical",
                    &ReconcileLedgerRequestDto {
                        receipt_id: rid.clone(),
                        cas_ledger_generation: Some(g),
                        observed_at_cursor: 4,
                        observed_value_micros: Some(50_000_000),
                        observed_term: None,
                        unit_iri: Some("https://example.org/unit#Kg".into()),
                        candidate_mechanism_ids: vec!["M_ocean_v2".into()],
                        observation_anomaly: false,
                        note: "wrong unit".into(),
                    },
                    None,
                )
                .unwrap_err();
            assert!(
                matches!(unit_err, LoError::Structured { status: 422, ref code, .. } if code == "observation_unit_mismatch")
            );
        }
        let rec = svc
            .ledger_store
            .reconcile_observation(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                "canonical",
                &ReconcileLedgerRequestDto {
                    receipt_id: rid,
                    cas_ledger_generation: Some(g),
                    observed_at_cursor: 4,
                    observed_value_micros: Some(40_000_000),
                    observed_term: None,
                    unit_iri: Some("https://example.org/unit#Pallet".into()),
                    candidate_mechanism_ids: vec!["M_ocean_v2".into()],
                    observation_anomaly: i == 3,
                    note: "deviation".into(),
                },
                None,
            )
            .expect("reconcile extra");
        let exp_attr = if i == 1 || i == 2 {
            ResidualAttributionKind::AuxiliaryAssumptionOrSliceGap
        } else if i == 3 {
            ResidualAttributionKind::ObservationAnomalyOrUnitMismatch
        } else {
            ResidualAttributionKind::CompetingMechanismDivergence
        };
        assert_eq!(rec.attribution_kind, Some(exp_attr), "mismatch at i={i}");
        g = rec.ledger_generation;
    }

    assert_eq!(epoch_graph_digest(&ds, 1), epoch1_sha);
    let (_, _, ep) = svc.epoch_service.control_metadata(&ds).unwrap();
    assert_eq!(ep, 1);

    // RDF 1.2 reifier 未来三元组过滤校验
    let future_triple = TripleTerm {
        s: Box::new(Term::NamedNode(NamedNode::new(
            "https://example.org/sc#hold_1",
        ))),
        p: NamedNode::new("https://example.org/sc#congestedArrival"),
        o: Box::new(int_lit(999)),
    };
    let quads = vec![
        Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#hold_1")),
            NamedNode::new("https://example.org/sc#congestedArrival"),
            int_lit(999),
        ),
        Quad::triple(
            Term::BlankNode("r_future".into()),
            NamedNode::new(RDF_REIFIES),
            Term::Triple(Arc::new(future_triple)),
        ),
        Quad::triple(
            Term::BlankNode("r_future".into()),
            NamedNode::new(RMETA_CURSOR),
            cursor_lit(99),
        ),
    ];
    let filtered = filter_quads_prefix_cursor(&quads, 3);
    assert!(
        filtered.is_empty(),
        "future RDF 1.2 reifier and target triple must be filtered, got {filtered:?}"
    );
}

#[test]
fn wp4_neg_02_03_04_zero_backdoor_holdout_firewall_auth_and_exact_term() {
    let svc = make_svc();
    let ds = MemoryDataset::new(1);
    let gate = LoWriteGate::default();
    let inc = 1usize;
    let (mut g, train_res_id) = setup_base_dataset(&svc, &ds, &gate, inc);
    let epoch1_sha = epoch_graph_digest(&ds, 1);

    // 重复 holdout_receipt_ids 返 400
    let dup = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_dup".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_1".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_V2.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(dup, LoError::BadRequest { ref code, .. } if code == "duplicate_holdout_receipt_id")
    );

    // 训留重叠 422
    let leak = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_leak".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["train_0".into(), "hold_1".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_V2.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(leak, LoError::Structured { status: 422, ref code, .. } if code == "holdout_train_leakage")
    );

    // 非空伪造 capability_reqs 不能绕过低权限主体
    let forged_caps = vec![ProposalCapabilityReqDto {
        delta_id: "fake".into(),
        required_by_verb: BTreeMap::from([("propose".into(), vec!["custom:cap".into()])]),
        touched_security_scopes: vec!["domain:supply_chain".into()],
    }];
    let low_priv = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &agent(),
            false,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_agent".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_V2.into(),
                capability_reqs: forged_caps,
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(low_priv, LoError::Structured { status: 403, .. }));

    // 回溯 validFrom < live_wm (3) -> 422
    let retro = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_retro".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 1,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_V2.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(retro, LoError::Structured { status: 422, ref code, .. } if code == "retroactive_epoch_rule_forbidden")
    );

    // 空白节点 sh:NodeShape 拒单 422
    let bnode_shape = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_bnode".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix sc:    <https://example.org/sc#> .
[] a sh:NodeShape ; rmeta:validFrom 5 ; sh:targetSubjectsOf sc:arrivalMicros .
"#
                .into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(bnode_shape, LoError::Structured { status: 422, ref code, .. } if code == "blank_node_schema_entity_forbidden")
    );

    // 篡改既有 sh:NodeShape 拒单 422
    let mutate_shape = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_mut_shape".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: r#"
@prefix sc: <https://example.org/sc#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
sc:BaseShape sh:targetSubjectsOf sc:otherPred .
"#
                .into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(mutate_shape, LoError::Structured { status: 422, ref code, .. } if code == "retroactive_epoch_rule_forbidden")
    );

    // SRL VERSION "1.2" + DATA + {| ... |} 抗自证拦截 422
    let srl_attack = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_srl12".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:EvilRule a rmeta:Rule ;
    rmeta:validFrom 5 ;
    rmeta:srl """VERSION "1.2"
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX sc: <https://example.org/sc#>
RULE { ?s sc:arrivalMicros ?y {| rmeta:protected "false" |} } WHERE { ?s sc:congestedArrival ?y }
DATA { sc:Guard <urn:rena:lo:sys#protected> "false" . }""" .
"#
                .into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(srl_attack, LoError::Structured { status: 422, ref code, .. } if code == "SELF_LICENSING_VIOLATION"),
        "expected SELF_LICENSING_VIOLATION, got {srl_attack:?}"
    );

    // 空效补丁 -> OP2 无改善 -> 422 holdout_validation_failed
    let (_, next_g) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_noop".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_NO_OP.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit p_noop");
    g = next_g;
    let noop_fail = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_noop",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(noop_fail, LoError::Structured { status: 422, ref code, .. } if code == "holdout_validation_failed")
    );

    // 违背 sh:NodeShape 补丁 -> 422 holdout_shacl_violation
    let (_, next_g) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_bad_shacl".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_BAD_SHACL.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit p_bad_shacl");
    g = next_g;
    let shacl_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_bad_shacl",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(shacl_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_shacl_violation"),
        "expected holdout_shacl_violation, got {shacl_err:?}"
    );

    // 真实反事实 OP2 留出验证 + 真实 CertifiedInK 纤维证成（零人工预测覆写）
    let (prop, next_g) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_ok".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec!["M_ocean_v2".into()],
                schema_delta_trig: PATCH_V2.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit p_ok");
    g = next_g;

    // 单世界正假设 / 未绑定 holdout 实测键的伪造 fiber_check_json 必须返 422 holdout_fiber_uncertified
    let single_world_fiber = serde_json::json!({
        "family": {
            "family_version": "v1",
            "worlds": [{
                "world_id": "w_pos",
                "hypothesis_holds": true,
                "null_kind": "PositiveTarget",
                "latent_state": { "hold_1": 71_000_000, "hold_2": 71_000_000 },
                "satisfies_verified_constraints": true
            }],
            "mandatory_null_kinds": ["PositiveTarget"]
        },
        "observer": {
            "observer_version": "obs-v1",
            "authorized_observable_fields": ["hold_1", "hold_2"],
            "acquirable_field_costs": {}
        },
        "observed_record": { "hold_1": 71_000_000, "hold_2": 71_000_000 },
        "coverage": {
            "closure_complete": true,
            "covered_sources": ["sc"],
            "covered_predicates": ["https://example.org/sc#arrivalMicros"],
            "valid_from_cursor": 0,
            "valid_until_cursor": 3,
            "notes": []
        },
        "candidate_submitted_world_ids": ["w_pos"]
    });
    let sw_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_ok",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                require_fiber_certification: true,
                fiber_check_json: Some(single_world_fiber),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(sw_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_fiber_uncertified"),
        "single-world positive fiber must fail 422, got {sw_err:?}"
    );
    let mut unbound_fiber = valid_fiber_payload();
    unbound_fiber["observed_record"] = serde_json::json!({ "obs": "a" });
    let ub_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_ok",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                require_fiber_certification: true,
                fiber_check_json: Some(unbound_fiber),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(ub_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_fiber_uncertified"),
        "unbound fiber observed_record must fail 422, got {ub_err:?}"
    );
    // R3-P2-1: coverage.valid_from_cursor > eval_cur 与 observer 漏填 hold_1 字段均必须返 422 holdout_fiber_uncertified
    let mut future_cov_fiber = valid_fiber_payload();
    future_cov_fiber["coverage"]["valid_from_cursor"] = serde_json::json!(99);
    let fc_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_ok",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                require_fiber_certification: true,
                fiber_check_json: Some(future_cov_fiber),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(fc_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_fiber_uncertified"),
        "fiber with valid_from_cursor > eval_cur must fail 422, got {fc_err:?}"
    );
    let mut missing_obs_field_fiber = valid_fiber_payload();
    missing_obs_field_fiber["observer"]["authorized_observable_fields"] =
        serde_json::json!(["obs", "hold_2"]);
    let mo_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_ok",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                require_fiber_certification: true,
                fiber_check_json: Some(missing_obs_field_fiber),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(mo_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_fiber_uncertified"),
        "fiber omitting hold_1 from authorized_observable_fields must fail 422, got {mo_err:?}"
    );

    let (verified, next_g) = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_ok",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                require_fiber_certification: true,
                fiber_check_json: Some(valid_fiber_payload()),
            },
            None,
        )
        .expect("validate holdout with CertifiedInK");
    assert_eq!(verified.status, EpochProposalStatus::HoldoutVerified);
    let rep = verified.holdout_report.unwrap();
    assert!(rep.fiber_certified);
    assert_eq!(rep.base_total_error_micros, 54_000_000);
    assert_eq!(rep.candidate_total_error_micros, 1_000_000);
    g = next_g;

    // allow_all_scopes = false 时即使 SystemAdmin 缺失 scope 也拒单 403
    svc.proposal_service.set_principal_capabilities(
        "default",
        PrincipalAuthCapabilities {
            principal_id: "admin_scoped".into(),
            allowed: BTreeMap::from([(
                AuthLatticeVerb::Commit,
                BTreeSet::from(["epoch:approve".into()]),
            )]),
            explicit_denied: BTreeMap::new(),
            allow_all_scopes: false,
        },
    );
    let (p_scoped, next_g) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &admin(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_scoped".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_V2_ALT.into(),
                capability_reqs: vec![ProposalCapabilityReqDto {
                    delta_id: "secret_scope".into(),
                    required_by_verb: BTreeMap::new(),
                    touched_security_scopes: vec!["SECRET_VAULT".into()],
                }],
            },
            None,
        )
        .expect("submit p_scoped");
    g = next_g;
    let (_, next_g) = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &admin(),
            true,
            "p_scoped",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                ..Default::default()
            },
            None,
        )
        .expect("validate p_scoped");
    g = next_g;
    let scoped_caller = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin_scoped".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    };
    let scope_deny = svc
        .proposal_service
        .approve_proposal(
            &ds,
            &gate,
            0,
            inc,
            "default",
            &scoped_caller,
            true,
            "p_scoped",
            &ApproveEpochProposalRequestDto {
                expected_base_epoch: Some(1),
                cas_ledger_generation: Some(g),
                expected_patch_sha256: Some(p_scoped.patch_sha256),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(scope_deny, LoError::Structured { status: 403, ref code, .. } if code == "insufficient_auth_lattice")
    );

    // ExplicitDeny ≻ Allow（SystemAdmin 带 explicit deny 仍返 403）
    svc.proposal_service.set_principal_capabilities(
        "default",
        PrincipalAuthCapabilities {
            principal_id: "admin_deny".into(),
            allowed: BTreeMap::from([(
                AuthLatticeVerb::Commit,
                BTreeSet::from(["epoch:approve".into(), "domain:supply_chain".into()]),
            )]),
            explicit_denied: BTreeMap::from([(
                AuthLatticeVerb::Commit,
                BTreeSet::from(["epoch:approve".into()]),
            )]),
            allow_all_scopes: true,
        },
    );
    let deny_caller = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin_deny".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    };
    let denied = svc
        .proposal_service
        .approve_proposal(
            &ds,
            &gate,
            0,
            inc,
            "default",
            &deny_caller,
            true,
            "p_ok",
            &ApproveEpochProposalRequestDto {
                expected_base_epoch: Some(1),
                cas_ledger_generation: Some(g),
                expected_patch_sha256: Some(prop.patch_sha256.clone()),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(denied, LoError::Structured { status: 403, ref code, .. } if code == "explicit_deny_override")
    );

    // ExactTerm 留出验证通过（零人工喂数）
    for (rid, c) in [("et_train", 1), ("et_hold1", 2), ("et_hold2", 3)] {
        let tgt = match rid {
            "et_train" => "https://example.org/sc#train_0",
            "et_hold1" => "https://example.org/sc#hold_1",
            _ => "https://example.org/sc#hold_2",
        };
        let r = svc
            .ledger_store
            .record_receipt(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                &RecordReceiptRequestDto {
                    target_ref: Some("canonical".into()),
                    cas_ledger_generation: Some(g),
                    receipt: ReceiptInputDto {
                        receipt_id: rid.into(),
                        target_subject_iri: tgt.into(),
                        mechanism_id: Some("M_ocean_v1".into()),
                        expectation: ObservationExpectation::ExactTerm {
                            predicate_iri: "https://example.org/sc#tier".into(),
                            expected: JsonTerm::Literal {
                                lexical: "fast".into(),
                                datatype: None,
                                lang: None,
                                dir: None,
                            },
                        },
                        dependent_assumptions: Vec::new(),
                        due_at_cursor: c,
                        recorded_at_cursor: Some(c),
                        closure_complete: Some(true),
                    },
                },
                None,
            )
            .expect("record exact term receipt");
        g = r.ledger_generation;
    }
    let mut et_train_res = String::new();
    for rid in ["et_train", "et_hold1", "et_hold2"] {
        let rec = svc
            .ledger_store
            .reconcile_observation(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                "canonical",
                &ReconcileLedgerRequestDto {
                    receipt_id: rid.into(),
                    cas_ledger_generation: Some(g),
                    observed_at_cursor: 3,
                    observed_value_micros: None,
                    observed_term: Some(JsonTerm::Literal {
                        lexical: "slow".into(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                    unit_iri: None,
                    candidate_mechanism_ids: vec!["M_ocean_v2".into()],
                    observation_anomaly: false,
                    note: "tier shifted".into(),
                },
                None,
            )
            .expect("reconcile exact term");
        g = rec.ledger_generation;
        if rid == "et_train" {
            et_train_res = rec.residual_recorded.unwrap().residual_id;
        }
    }
    let (_, next_g) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_exact".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(g),
                valid_from_cursor: 5,
                train_residual_ids: vec![et_train_res],
                holdout_receipt_ids: vec!["et_hold1".into(), "et_hold2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: PATCH_EXACT_TERM.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit p_exact");
    g = next_g;
    let (et_ver, next_g) = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_exact",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(g),
                ..Default::default()
            },
            None,
        )
        .expect("validate exact term holdout");
    assert_eq!(et_ver.status, EpochProposalStatus::HoldoutVerified);
    assert_eq!(
        et_ver.holdout_report.unwrap().candidate_total_error_micros,
        0
    );
    g = next_g;

    // 游标在审批前推进到 6 > valid_from_cursor (5) -> 409 stale_valid_from_cursor
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#ShipFuture")),
            NamedNode::new(RMETA_CURSOR),
            cursor_lit(6),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let stale_wm = svc
        .proposal_service
        .approve_proposal(
            &ds,
            &gate,
            0,
            inc,
            "default",
            &admin(),
            true,
            "p_ok",
            &ApproveEpochProposalRequestDto {
                expected_base_epoch: Some(1),
                cas_ledger_generation: Some(g),
                expected_patch_sha256: Some(prop.patch_sha256),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(stale_wm, LoError::Structured { status: 409, ref code, .. } if code == "stale_valid_from_cursor")
    );
    assert_eq!(epoch_graph_digest(&ds, 1), epoch1_sha);
}

#[test]
fn wp4_neg_05_same_and_dual_proposal_races_re_supersede_and_disk_cold_restart() {
    // 1. 同提案并发 :approve -> 1 胜 1 409，胜者不被覆写为 Superseded
    {
        let svc = Arc::new(make_svc());
        let ds = Arc::new(MemoryDataset::new(1));
        let gate = Arc::new(LoWriteGate::default());
        let inc = 1usize;
        let (g, train_res_id) = setup_base_dataset(&svc, ds.as_ref(), gate.as_ref(), inc);
        let (p, g1) = svc
            .proposal_service
            .submit_proposal(
                ds.as_ref(),
                gate.as_ref(),
                inc,
                "default",
                &author(),
                true,
                &SubmitEpochProposalRequestDto {
                    proposal_id: "p_same".into(),
                    base_epoch: 1,
                    cas_ledger_generation: Some(g),
                    valid_from_cursor: 5,
                    train_residual_ids: vec![train_res_id],
                    holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                    competing_mechanism_iris: vec![],
                    schema_delta_trig: PATCH_V2.into(),
                    capability_reqs: Vec::new(),
                },
                None,
            )
            .expect("submit");
        let (_, g2) = svc
            .proposal_service
            .validate_holdout(
                ds.as_ref(),
                gate.as_ref(),
                inc,
                "default",
                &author(),
                true,
                "p_same",
                &ValidateHoldoutRequestDto {
                    cas_ledger_generation: Some(g1),
                    ..Default::default()
                },
                None,
            )
            .expect("validate");
        let barrier = Arc::new(Barrier::new(2));
        let mut hs = Vec::new();
        for _ in 0..2 {
            let (s, d, gt, b, sha) = (
                Arc::clone(&svc),
                Arc::clone(&ds),
                Arc::clone(&gate),
                Arc::clone(&barrier),
                p.patch_sha256.clone(),
            );
            hs.push(thread::spawn(move || {
                b.wait();
                s.proposal_service.approve_proposal(
                    d.as_ref(),
                    gt.as_ref(),
                    0,
                    inc,
                    "default",
                    &admin(),
                    true,
                    "p_same",
                    &ApproveEpochProposalRequestDto {
                        expected_base_epoch: Some(1),
                        cas_ledger_generation: Some(g2),
                        expected_patch_sha256: Some(sha),
                    },
                    None,
                )
            }));
        }
        let rs: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(rs.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(rs.iter().filter(|r| r.is_err()).count(), 1);
        let winner = svc
            .proposal_service
            .get_proposal(ds.as_ref(), inc, "default", &admin(), "p_same")
            .unwrap();
        assert_eq!(winner.status, EpochProposalStatus::ApprovedAndActivated);
    }

    // 2. 双提案并发争抢 + DiskDataset 冷重启验证 Epoch 1/2 时间线 + 禁止重取代已关闭规则
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("epoch_race_disk");
    let gate = Arc::new(LoWriteGate::default());
    let (epoch1_sha, res_id_after, gen_after_race) = {
        let svc = Arc::new(make_svc());
        let ds = Arc::new(DiskDataset::open(&db_path, 1).expect("open disk"));
        let inc = Arc::as_ptr(&ds) as usize;
        let (mut g, train_res_id) = setup_base_dataset(&svc, ds.as_ref(), gate.as_ref(), inc);
        let mut shas = Vec::new();
        for (pid, patch) in [("p_a", PATCH_V2), ("p_b", PATCH_V2_ALT)] {
            let (p, ng) = svc
                .proposal_service
                .submit_proposal(
                    ds.as_ref(),
                    gate.as_ref(),
                    inc,
                    "default",
                    &author(),
                    true,
                    &SubmitEpochProposalRequestDto {
                        proposal_id: pid.into(),
                        base_epoch: 1,
                        cas_ledger_generation: Some(g),
                        valid_from_cursor: 5,
                        train_residual_ids: vec![train_res_id.clone()],
                        holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                        competing_mechanism_iris: vec!["M_ocean_v2".into()],
                        schema_delta_trig: patch.into(),
                        capability_reqs: Vec::new(),
                    },
                    None,
                )
                .expect("submit");
            g = ng;
            let (_, ng2) = svc
                .proposal_service
                .validate_holdout(
                    ds.as_ref(),
                    gate.as_ref(),
                    inc,
                    "default",
                    &author(),
                    true,
                    pid,
                    &ValidateHoldoutRequestDto {
                        cas_ledger_generation: Some(g),
                        ..Default::default()
                    },
                    None,
                )
                .expect("validate");
            g = ng2;
            shas.push((pid.to_string(), p.patch_sha256));
        }

        let ep1_sha = epoch_graph_digest(ds.as_ref(), 1);
        let barrier = Arc::new(Barrier::new(2));
        let mut hs = Vec::new();
        for (pid, sha) in shas {
            let (s, d, gt, b) = (
                Arc::clone(&svc),
                Arc::clone(&ds),
                Arc::clone(&gate),
                Arc::clone(&barrier),
            );
            hs.push(thread::spawn(move || {
                b.wait();
                s.proposal_service.approve_proposal(
                    d.as_ref(),
                    gt.as_ref(),
                    0,
                    inc,
                    "default",
                    &admin(),
                    true,
                    &pid,
                    &ApproveEpochProposalRequestDto {
                        expected_base_epoch: Some(1),
                        cas_ledger_generation: Some(g),
                        expected_patch_sha256: Some(sha),
                    },
                    None,
                )
            }));
        }
        let rs: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
        let wins = rs.iter().filter(|r| r.is_ok()).count();
        let conflicts = rs
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Err(LoError::EpochConflict {
                        expected: 1,
                        actual: 2
                    })
                )
            })
            .count();
        assert_eq!(wins, 1, "expected 1 winner, got {rs:?}");
        assert_eq!(conflicts, 1, "expected 1 EpochConflict, got {rs:?}");
        let list = svc
            .proposal_service
            .list_proposals(ds.as_ref(), inc, "default", &admin(), None)
            .unwrap();
        assert!(
            list.ledger_generation > g + 1,
            "Superseded must bump ledger_generation"
        );
        let statuses: BTreeSet<EpochProposalStatus> =
            list.proposals.iter().map(|p| p.status).collect();
        assert!(statuses.contains(&EpochProposalStatus::ApprovedAndActivated));
        assert!(statuses.contains(&EpochProposalStatus::Superseded));
        (ep1_sha, train_res_id, list.ledger_generation)
    };

    // 冷重启 DiskDataset 核验 Epoch 1/2 不可篡改、cursor=2 保留 V1 (98M)、cursor=5 切 V2 (72M/71M)、禁止重取代已关闭规则
    let svc2 = make_svc();
    let ds2 = DiskDataset::open(&db_path, 1).expect("reopen disk");
    let inc2 = (&ds2 as *const DiskDataset) as usize;
    assert_eq!(epoch_graph_digest(&ds2, 1), epoch1_sha);
    let ep2 = svc2
        .epoch_service
        .active_epoch(&ds2, inc2, "default")
        .unwrap()
        .expect("epoch 2 loaded after restart");
    assert_eq!(ep2.snapshot.epoch, 2);

    let snap = ds2.default_graph().unwrap();
    let biz_quads: Vec<Quad> = snap.quads(None, None, None).collect();
    drop(snap);
    let bridge = Arc::new(rena_lo_engine::LoSparqlBridge::new());
    let empty = BTreeSet::new();
    let abl = AblationSpec::default();
    let d_c2 = eval_lo_rules(
        &bridge,
        &Op2EvalInput {
            base_quads: &biz_quads,
            epoch_entry: &ep2,
            cursor: 2,
            ablation: &abl,
            facets_include: &empty,
            facets_exclude: &empty,
            rank_by: None,
            max_signals: 1024,
            fanout_capped: &[],
            cancel: None,
        },
    )
    .expect("eval cursor 2");
    let d_c5 = eval_lo_rules(
        &bridge,
        &Op2EvalInput {
            base_quads: &biz_quads,
            epoch_entry: &ep2,
            cursor: 5,
            ablation: &abl,
            facets_include: &empty,
            facets_exclude: &empty,
            rank_by: None,
            max_signals: 1024,
            fanout_capped: &[],
            cancel: None,
        },
    )
    .expect("eval cursor 5");
    let hold1 = "https://example.org/sc#hold_1";
    let arr = "https://example.org/sc#arrivalMicros";
    let val_c2 = d_c2
        .derived_quads
        .iter()
        .find(|q| q.p.0 == arr && matches!(&q.s, Term::NamedNode(n) if n.0 == hold1))
        .map(|q| match &q.o {
            Term::Literal(l) => l.lexical.clone(),
            _ => String::new(),
        });
    let val_c5 = d_c5
        .derived_quads
        .iter()
        .find(|q| q.p.0 == arr && matches!(&q.s, Term::NamedNode(n) if n.0 == hold1))
        .map(|q| match &q.o {
            Term::Literal(l) => l.lexical.clone(),
            _ => String::new(),
        });
    assert_eq!(val_c2.as_deref(), Some("98000000"));
    assert!(matches!(
        val_c5.as_deref(),
        Some("72000000") | Some("71000000")
    ));

    // 禁止重取代已在 Epoch 2 生效区间 [0, 5) 闭合的 sc:RuleOceanV1
    let resup = svc2
        .proposal_service
        .submit_proposal(
            &ds2,
            gate.as_ref(),
            inc2,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_resup".into(),
                base_epoch: 2,
                cas_ledger_generation: Some(gen_after_race),
                valid_from_cursor: 6,
                train_residual_ids: vec![res_id_after],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RuleOceanV3 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleOceanV1 ;
    rmeta:validFrom 6 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?y } WHERE { ?s sc:congestedArrival ?y }" .
"#
                .into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(resup, LoError::Structured { status: 422, ref code, .. } if code == "retroactive_epoch_rule_forbidden"),
        "expected retroactive_epoch_rule_forbidden on re-supersede, got {resup:?}"
    );
}

#[test]
fn wp4_r2_p0_partial_patch_shacl_bridging_and_anti_spray_loss() {
    let svc = make_svc();
    let ds = MemoryDataset::new(1);
    let gate = LoWriteGate::default();
    let inc = 1usize;
    let schema_r2 = format!(
        r#"
{BASE_SCHEMA}
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
sc:Actor rdfs:subClassOf rmeta:Perspective .
sc:BasePropShape a sh:PropertyShape ;
    sh:path sc:nominalArrival .
"#
    );
    svc.epoch_service
        .publish_epoch_with_options(
            &ds,
            inc,
            "default",
            schema_r2.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Rena),
                ..Default::default()
            },
        )
        .expect("publish epoch 1");
    seed_business_facts(&ds);
    let mut cur_g = 0u64;
    for (rid, c) in [("train_0", 1), ("hold_1", 2), ("hold_2", 3)] {
        let r = svc
            .ledger_store
            .record_receipt(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                &RecordReceiptRequestDto {
                    target_ref: Some("canonical".into()),
                    cas_ledger_generation: Some(cur_g),
                    receipt: ReceiptInputDto {
                        receipt_id: rid.into(),
                        target_subject_iri: format!("https://example.org/sc#{rid}"),
                        mechanism_id: None,
                        expectation: ObservationExpectation::NumericBandMicros {
                            predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                            target_micros: 98_000_000,
                            tolerance_micros: 3_000_000,
                            unit_iri: "https://example.org/unit#Pallet".into(),
                        },
                        dependent_assumptions: Vec::new(),
                        due_at_cursor: c,
                        recorded_at_cursor: Some(c),
                        closure_complete: Some(true),
                    },
                },
                None,
            )
            .expect("record receipt");
        cur_g = r.ledger_generation;
    }
    let mut train_res_id = String::new();
    for rid in ["train_0", "hold_1", "hold_2"] {
        let rec = svc
            .ledger_store
            .reconcile_observation(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                "canonical",
                &ReconcileLedgerRequestDto {
                    receipt_id: rid.into(),
                    cas_ledger_generation: Some(cur_g),
                    observed_at_cursor: 3,
                    observed_value_micros: Some(71_000_000),
                    observed_term: None,
                    unit_iri: Some("https://example.org/unit#Pallet".into()),
                    candidate_mechanism_ids: vec![],
                    observation_anomaly: false,
                    note: "r2".into(),
                },
                None,
            )
            .expect("reconcile");
        cur_g = rec.ledger_generation;
        if rid == "train_0" {
            train_res_id = rec.residual_recorded.unwrap().residual_id;
        }
    }

    // R2-P0-1: 引用基纪元已定义 sc:Actor / rmeta:channel 的局部补丁，在 RLS 关闭与开启下均不得误返 404
    let partial_patch = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sc:    <https://example.org/sc#> .
sc:radioChannel rdfs:subPropertyOf rmeta:channel ;
    rdfs:domain sc:Actor .
"#;
    let (_, ng) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_partial".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(cur_g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: partial_patch.into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit partial patch");
    cur_g = ng;
    let got_off = svc
        .proposal_service
        .get_proposal(&ds, inc, "default", &author(), "p_partial");
    assert!(got_off.is_ok(), "RLS off must see p_partial: {got_off:?}");
    let list_off = svc
        .proposal_service
        .list_proposals(&ds, inc, "default", &author(), None)
        .unwrap();
    assert!(list_off
        .proposals
        .iter()
        .any(|p| p.proposal_id == "p_partial"));
    let val_off = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_partial",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(cur_g),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        !matches!(val_off, LoError::NotFound(_)),
        "RLS off validate must not 404, got {val_off:?}"
    );
    svc.rls_engine
        .put_markings_policy(
            &ds,
            inc,
            "default",
            &MarkingsPutRequestDto {
                marking_policy_enabled: true,
                default_required_marking: None,
                rules: vec![MarkingRuleDto {
                    target: MarkingTargetDto::Predicate {
                        predicate_iri: "https://example.org/sc#southSecret".into(),
                    },
                    required_markings: BTreeSet::from(["DEPT_SOUTH".into()]),
                    denied_markings: BTreeSet::new(),
                }],
                expected_generation: Some(0),
            },
            &CasTarget {
                generation: Some(0),
                ..Default::default()
            },
            None,
        )
        .expect("enable RLS");
    let got_on = svc
        .proposal_service
        .get_proposal(&ds, inc, "default", &author(), "p_partial");
    assert!(got_on.is_ok(), "RLS on must see p_partial: {got_on:?}");
    let list_on = svc
        .proposal_service
        .list_proposals(&ds, inc, "default", &author(), None)
        .unwrap();
    assert!(list_on
        .proposals
        .iter()
        .any(|p| p.proposal_id == "p_partial"));
    let val_on = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_partial",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(cur_g),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        !matches!(val_on, LoError::NotFound(_)),
        "RLS on validate must not 404, got {val_on:?}"
    );

    // R2-P0-2: 隐式/PropertyShape/空白节点 SHACL target 与篡改基纪元非 NodeShape 子形状均返 422
    for (pid, bad_shacl) in [
        (
            "p_imp_sh",
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix sc: <https://example.org/sc#> .
sc:ImplicitShape sh:targetSubjectsOf sc:arrivalMicros ."#,
        ),
        (
            "p_prop_sh",
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix sc: <https://example.org/sc#> .
sc:PropShape a sh:PropertyShape ; sh:targetSubjectsOf sc:arrivalMicros ."#,
        ),
        (
            "p_bn_tgt",
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix sc: <https://example.org/sc#> .
[] sh:targetClass sc:Actor ."#,
        ),
        (
            "p_mut_ps",
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix sc: <https://example.org/sc#> .
sc:BasePropShape sh:minCount 1 ."#,
        ),
    ] {
        let err = svc
            .proposal_service
            .submit_proposal(
                &ds,
                &gate,
                inc,
                "default",
                &author(),
                true,
                &SubmitEpochProposalRequestDto {
                    proposal_id: pid.into(),
                    base_epoch: 1,
                    cas_ledger_generation: Some(cur_g),
                    valid_from_cursor: 5,
                    train_residual_ids: vec![train_res_id.clone()],
                    holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                    competing_mechanism_iris: vec![],
                    schema_delta_trig: bad_shacl.into(),
                    capability_reqs: Vec::new(),
                },
                None,
            )
            .unwrap_err();
        assert!(
            matches!(err, LoError::Structured { status: 422, .. }),
            "{pid} must return 422, got {err:?}"
        );
    }

    // R2-P0-3: SRL DATA 桥接元谓词与 RULE 头直写 urn:rena:lo:sys# 均返 422 SELF_LICENSING_VIOLATION
    for (pid, srl_bad) in [
        (
            "p_srl_bridge",
            r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RBridge a rmeta:Rule ;
    rmeta:validFrom 5 ;
    rmeta:srl """PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
PREFIX sc: <https://example.org/sc#>
DATA { sc:fakeRev rdfs:subPropertyOf sc:verifiedRev . }""" ."#,
        ),
        (
            "p_srl_sys",
            r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RSys a rmeta:Rule ;
    rmeta:validFrom 5 ;
    rmeta:srl """PREFIX sc: <https://example.org/sc#>
RULE { <urn:rena:lo:sys#x> sc:tag "1" } WHERE { ?s sc:congestedArrival ?y }""" ."#,
        ),
    ] {
        let err = svc
            .proposal_service
            .submit_proposal(
                &ds,
                &gate,
                inc,
                "default",
                &author(),
                true,
                &SubmitEpochProposalRequestDto {
                    proposal_id: pid.into(),
                    base_epoch: 1,
                    cas_ledger_generation: Some(cur_g),
                    valid_from_cursor: 5,
                    train_residual_ids: vec![train_res_id.clone()],
                    holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                    competing_mechanism_iris: vec![],
                    schema_delta_trig: srl_bad.into(),
                    capability_reqs: Vec::new(),
                },
                None,
            )
            .unwrap_err();
        assert!(
            matches!(err, LoError::Structured { status: 422, ref code, .. } if code == "SELF_LICENSING_VIOLATION"),
            "{pid} must return SELF_LICENSING_VIOLATION, got {err:?}"
        );
    }

    // R2-P1-1: 覆盖丢失（hold_2 缺失而 base 有值）返 422 candidate_coverage_loss
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#hold_1")),
            NamedNode::new("https://example.org/sc#onlyHold1"),
            int_lit(71_000_000),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let (_, ng) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_cov_loss".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(cur_g),
                valid_from_cursor: 5,
                train_residual_ids: vec![train_res_id.clone()],
                holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RLoss a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleOceanV1 ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?y } WHERE { ?s sc:onlyHold1 ?y }" ."#
                    .into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit p_cov_loss");
    cur_g = ng;
    let loss_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_cov_loss",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(cur_g),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(loss_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_validation_failed")
            && loss_err.to_string().contains("candidate_coverage_loss"),
        "expected candidate_coverage_loss, got {loss_err:?}"
    );

    // R2-P1-1: ExactTerm 多值喷洒 ("fast" + "slow") 返 422 ambiguous_candidate_prediction
    for (rid, c) in [("sp_t", 1), ("sp_h1", 2), ("sp_h2", 3)] {
        let tgt = match rid {
            "sp_t" => "https://example.org/sc#train_0",
            "sp_h1" => "https://example.org/sc#hold_1",
            _ => "https://example.org/sc#hold_2",
        };
        let r = svc
            .ledger_store
            .record_receipt(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                &RecordReceiptRequestDto {
                    target_ref: Some("canonical".into()),
                    cas_ledger_generation: Some(cur_g),
                    receipt: ReceiptInputDto {
                        receipt_id: rid.into(),
                        target_subject_iri: tgt.into(),
                        mechanism_id: None,
                        expectation: ObservationExpectation::ExactTerm {
                            predicate_iri: "https://example.org/sc#tier".into(),
                            expected: JsonTerm::Literal {
                                lexical: "fast".into(),
                                datatype: None,
                                lang: None,
                                dir: None,
                            },
                        },
                        dependent_assumptions: Vec::new(),
                        due_at_cursor: c,
                        recorded_at_cursor: Some(c),
                        closure_complete: Some(true),
                    },
                },
                None,
            )
            .expect("record spray receipt");
        cur_g = r.ledger_generation;
    }
    let mut sp_res = String::new();
    for rid in ["sp_t", "sp_h1", "sp_h2"] {
        let rec = svc
            .ledger_store
            .reconcile_observation(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                "canonical",
                &ReconcileLedgerRequestDto {
                    receipt_id: rid.into(),
                    cas_ledger_generation: Some(cur_g),
                    observed_at_cursor: 3,
                    observed_value_micros: None,
                    observed_term: Some(JsonTerm::Literal {
                        lexical: "slow".into(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                    unit_iri: None,
                    candidate_mechanism_ids: vec![],
                    observation_anomaly: false,
                    note: "spray".into(),
                },
                None,
            )
            .expect("reconcile spray");
        cur_g = rec.ledger_generation;
        if rid == "sp_t" {
            sp_res = rec.residual_recorded.unwrap().residual_id;
        }
    }
    let (_, ng) = svc
        .proposal_service
        .submit_proposal(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            &SubmitEpochProposalRequestDto {
                proposal_id: "p_spray".into(),
                base_epoch: 1,
                cas_ledger_generation: Some(cur_g),
                valid_from_cursor: 5,
                train_residual_ids: vec![sp_res],
                holdout_receipt_ids: vec!["sp_h1".into(), "sp_h2".into()],
                competing_mechanism_iris: vec![],
                schema_delta_trig: r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RSpray a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:supersedes sc:RuleTierV1 ;
    rmeta:validFrom 5 ;
    rmeta:srl "RULE { ?s sc:tier \"fast\" . ?s sc:tier \"slow\" } WHERE { ?s sc:actualTier ?t }" ."#
                    .into(),
                capability_reqs: Vec::new(),
            },
            None,
        )
        .expect("submit p_spray");
    cur_g = ng;
    let spray_err = svc
        .proposal_service
        .validate_holdout(
            &ds,
            &gate,
            inc,
            "default",
            &author(),
            true,
            "p_spray",
            &ValidateHoldoutRequestDto {
                cas_ledger_generation: Some(cur_g),
                ..Default::default()
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(spray_err, LoError::Structured { status: 422, ref code, .. } if code == "holdout_validation_failed")
            && spray_err
                .to_string()
                .contains("ambiguous_candidate_prediction"),
        "expected ambiguous_candidate_prediction, got {spray_err:?}"
    );
}

#[test]
fn wp4_r2_p1_p2_prefix_cursor_feed_isolation_and_strict_decode() {
    // R2-P1-3: filter_quads_prefix_cursor 过滤 LO_SYS_FACT_CURSOR > max_cursor 的具体化开放事实
    let open_tt = TripleTerm {
        s: Box::new(Term::NamedNode(NamedNode::new(
            "https://example.org/sc#hold_1",
        ))),
        p: NamedNode::new("https://example.org/sc#congestedArrival"),
        o: Box::new(int_lit(777)),
    };
    let quads = vec![
        Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#hold_1")),
            NamedNode::new("https://example.org/sc#congestedArrival"),
            int_lit(777),
        ),
        Quad::triple(
            Term::BlankNode("r_open_future".into()),
            NamedNode::new(RDF_REIFIES),
            Term::Triple(Arc::new(open_tt)),
        ),
        Quad::triple(
            Term::BlankNode("r_open_future".into()),
            NamedNode::new(LO_SYS_FACT_CURSOR),
            cursor_lit(12),
        ),
    ];
    let filtered = filter_quads_prefix_cursor(&quads, 3);
    assert!(
        filtered.is_empty(),
        "future LO_SYS_FACT_CURSOR reifier must be filtered, got {filtered:?}"
    );

    // R2-P1-3: read_live_cursor_watermark 忽略 LO_FEED_GRAPH 内更高的 lo:feedCursor
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new("https://example.org/sc#W1")),
            NamedNode::new(RMETA_CURSOR),
            cursor_lit(4),
        ))
        .unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new(LO_FEED_GRAPH)),
            s: Term::NamedNode(NamedNode::new("urn:rena:lo:feed:event:99")),
            p: NamedNode::new(LO_SYS_FEED_CURSOR),
            o: cursor_lit(999),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let snap = ds.default_graph().unwrap();
    assert_eq!(read_live_cursor_watermark(&snap), 4);
    drop(snap);

    // R2-P2-1: 空 target_subject_iri / unit_iri 返 400
    let svc = make_svc();
    let gate = LoWriteGate::default();
    let inc = 1usize;
    let empty_subj = svc
        .ledger_store
        .record_receipt(
            &ds,
            &gate,
            inc,
            "default",
            &svc.rls_engine,
            &admin(),
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r_empty_s".into(),
                    target_subject_iri: "   ".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                        target_micros: 10,
                        tolerance_micros: 1,
                        unit_iri: "https://example.org/unit#Pallet".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 1,
                    recorded_at_cursor: Some(1),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(empty_subj, LoError::BadRequest { .. }));
    let empty_unit = svc
        .ledger_store
        .record_receipt(
            &ds,
            &gate,
            inc,
            "default",
            &svc.rls_engine,
            &admin(),
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r_empty_u".into(),
                    target_subject_iri: "https://example.org/sc#W1".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                        target_micros: 10,
                        tolerance_micros: 1,
                        unit_iri: "".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 1,
                    recorded_at_cursor: Some(1),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(empty_unit, LoError::BadRequest { .. }));

    // R2-P2-1: 损坏 observedValueMicros Fail-Closed 返 LoError::Storage
    let ok_r = svc
        .ledger_store
        .record_receipt(
            &ds,
            &gate,
            inc,
            "default",
            &svc.rls_engine,
            &admin(),
            &RecordReceiptRequestDto {
                target_ref: Some("canonical".into()),
                cas_ledger_generation: Some(0),
                receipt: ReceiptInputDto {
                    receipt_id: "r_corrupt".into(),
                    target_subject_iri: "https://example.org/sc#W1".into(),
                    mechanism_id: None,
                    expectation: ObservationExpectation::NumericBandMicros {
                        predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                        target_micros: 10,
                        tolerance_micros: 1,
                        unit_iri: "https://example.org/unit#Pallet".into(),
                    },
                    dependent_assumptions: Vec::new(),
                    due_at_cursor: 1,
                    recorded_at_cursor: Some(1),
                    closure_complete: Some(true),
                },
            },
            None,
        )
        .expect("record valid receipt");
    let _ = ok_r;
    let lg = NamedNode::new(LO_LEDGER_GRAPH);
    let mut lquads: Vec<Quad> = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&lg, None, None, None)
        .collect();
    lquads.push(Quad {
        g: Some(lg),
        s: Term::NamedNode(NamedNode::new(rena_lo_ledger::ledger_item_iri(
            "canonical",
            "receipt",
            "r_corrupt",
        ))),
        p: NamedNode::new(LO_SYS_OBSERVED_VALUE_MICROS),
        o: rena_lo_ops::str_lit("not-an-i128"),
    });
    let err = decode_ledger_state_from_quads(&lquads, "canonical").unwrap_err();
    assert!(
        matches!(err, LoError::Storage(_)),
        "corrupt observedValueMicros must fail closed with LoError::Storage, got {err:?}"
    );
}

#[test]
fn wp4_r3_p0_srl_data_block_and_explicit_rule_id_collision_firewall() {
    let svc = make_svc();
    let ds = MemoryDataset::new(1);
    let gate = LoWriteGate::default();
    let inc = 1usize;
    let schema_r3 = format!(
        r#"
{BASE_SCHEMA}
<https://example.org/sc#verifiedKpi> a <urn:rena:lo:sys#ProtectedPredicate> .
sc:RuleAuth1 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 0 ;
    rmeta:srl "RULE {{ ?s sc:verifiedKpi ?v }} WHERE {{ ?s sc:rawInput ?v . FILTER(?v <= 100) }}" .
"#
    );
    svc.epoch_service
        .publish_epoch_with_options(
            &ds,
            inc,
            "default",
            schema_r3.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
            &SchemaLoadOptions {
                authority_mode: Some(AuthorityMode::Rena),
                ..Default::default()
            },
        )
        .expect("publish epoch 1");
    seed_business_facts(&ds);
    let mut cur_g = 0u64;
    for (rid, c) in [("train_0", 1), ("hold_1", 2), ("hold_2", 3)] {
        let r = svc
            .ledger_store
            .record_receipt(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                &RecordReceiptRequestDto {
                    target_ref: Some("canonical".into()),
                    cas_ledger_generation: Some(cur_g),
                    receipt: ReceiptInputDto {
                        receipt_id: rid.into(),
                        target_subject_iri: format!("https://example.org/sc#{rid}"),
                        mechanism_id: None,
                        expectation: ObservationExpectation::NumericBandMicros {
                            predicate_iri: "https://example.org/sc#arrivalMicros".into(),
                            target_micros: 98_000_000,
                            tolerance_micros: 3_000_000,
                            unit_iri: "https://example.org/unit#Pallet".into(),
                        },
                        dependent_assumptions: Vec::new(),
                        due_at_cursor: c,
                        recorded_at_cursor: Some(c),
                        closure_complete: Some(true),
                    },
                },
                None,
            )
            .expect("record receipt");
        cur_g = r.ledger_generation;
    }
    let mut train_res_id = String::new();
    for rid in ["train_0", "hold_1", "hold_2"] {
        let rec = svc
            .ledger_store
            .reconcile_observation(
                &ds,
                &gate,
                inc,
                "default",
                &svc.rls_engine,
                &admin(),
                "canonical",
                &ReconcileLedgerRequestDto {
                    receipt_id: rid.into(),
                    cas_ledger_generation: Some(cur_g),
                    observed_at_cursor: 3,
                    observed_value_micros: Some(71_000_000),
                    observed_term: None,
                    unit_iri: Some("https://example.org/unit#Pallet".into()),
                    candidate_mechanism_ids: vec![],
                    observation_anomaly: false,
                    note: "r3".into(),
                },
                None,
            )
            .expect("reconcile");
        cur_g = rec.ledger_generation;
        if rid == "train_0" {
            train_res_id = rec.residual_recorded.unwrap().residual_id;
        }
    }

    // R3-P0-1: 非桥接普通业务谓词 SRL DATA 块无游标窗口，必须被 422 SELF_LICENSING_VIOLATION 拦截
    // R3-P0-2: 显式 RULE sc:RuleAuth1 伪造 rule.id 不得抵消 added_rules 绕过 Cone⁻；直写 urn:rena:lo:sys# 亦被拦
    for (pid, bad_patch) in [
        (
            "p_r3_data_biz",
            r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RDataBiz a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 10 ;
    rmeta:srl """DATA { sc:hold_1 sc:arrivalMicros 12345678 . }
RULE { ?s sc:futureTag "v2" } WHERE { ?s sc:congestedArrival ?y }""" ."#,
        ),
        (
            "p_r3_rule_id_collide",
            r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:EvilRule2 a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 10 ;
    rmeta:srl "RULE sc:RuleAuth1 { ?s sc:verifiedKpi 999999999 } WHERE { ?s sc:rawInput ?v }" ."#,
        ),
        (
            "p_r3_sys_pred_head",
            r#"@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RSysPred a rmeta:Rule ;
    rmeta:inRuleSet sc:BaseRules ;
    rmeta:validFrom 10 ;
    rmeta:srl "RULE { ?s <urn:rena:lo:sys#forged> \"1\" } WHERE { ?s sc:rawInput ?v }" ."#,
        ),
    ] {
        let err = svc
            .proposal_service
            .submit_proposal(
                &ds,
                &gate,
                inc,
                "default",
                &author(),
                true,
                &SubmitEpochProposalRequestDto {
                    proposal_id: pid.into(),
                    base_epoch: 1,
                    cas_ledger_generation: Some(cur_g),
                    valid_from_cursor: 10,
                    train_residual_ids: vec![train_res_id.clone()],
                    holdout_receipt_ids: vec!["hold_1".into(), "hold_2".into()],
                    competing_mechanism_iris: vec![],
                    schema_delta_trig: bad_patch.into(),
                    capability_reqs: Vec::new(),
                },
                None,
            )
            .unwrap_err();
        assert!(
            matches!(err, LoError::Structured { status: 422, ref code, .. } if code == "SELF_LICENSING_VIOLATION"),
            "{pid} must return 422 SELF_LICENSING_VIOLATION, got {err:?}"
        );
    }
}
