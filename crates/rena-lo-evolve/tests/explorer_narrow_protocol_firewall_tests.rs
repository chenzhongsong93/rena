// 覆盖:§causal-execution#RENA-CE-L2-04 EXP-INT-001..004 (T-07)

use rena_lo_engine::{LoAwakenService, RowSecurityEngine, SchemaEpochService, SchemaLoadOptions};
use rena_lo_evolve::{runtime::LoRuntimeManager, LoEvolveService, SolverRegistry};
use rena_lo_spi::explorer::{
    BottleneckCandidateConstraintDto, BottleneckRequestDto, ExplorerChangeSlot,
    ExplorerInboundProposal, InvariantCertificateSpec, WeightedStockTermDto, EXPLORER_PROTOCOL_V1,
};
use rena_lo_spi::rls::{MarkingRuleDto, MarkingTargetDto, MarkingsPutRequestDto};
use rena_lo_spi::{AuthorityMode, CasTarget, JsonTerm, LoRef, NextPromotionGate, RippleQuadJson};
use rena_rdf::parser::RdfFormat;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, PrincipalMarkings, RlsPrincipalTier, WriteTx};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn admin_pm() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "admin".into(),
        tier: RlsPrincipalTier::SystemAdmin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
    }
}

fn east_ops_pm() -> PrincipalMarkings {
    PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "east-ops".into(),
        tier: RlsPrincipalTier::RestrictedCaller,
        allow_markings: BTreeSet::from(["DEPT_EAST".into()]),
        deny_markings: BTreeSet::new(),
    }
}

fn make_svc() -> (
    LoEvolveService,
    Arc<SchemaEpochService>,
    Arc<RowSecurityEngine>,
) {
    let ep = Arc::new(SchemaEpochService::new());
    let rls = Arc::new(RowSecurityEngine::new());
    let svc = LoEvolveService::new(
        Arc::clone(&ep),
        Arc::new(LoAwakenService::new(Arc::clone(&ep))),
        Arc::clone(&rls),
        Arc::new(SolverRegistry::with_builtin_deterministic_solvers().unwrap()),
        Arc::new(LoRuntimeManager::new()),
    );
    (svc, ep, rls)
}

fn seed_sc_dataset(south_reserve: &str) -> Arc<MemoryDataset> {
    let ds = Arc::new(MemoryDataset::new(1));
    let mut tx = ds.begin_write().unwrap();
    let east_g = NamedNode::new("https://example.org/graphs/east");
    let south_g = NamedNode::new("https://example.org/graphs/south");
    tx.insert(&Quad {
        g: Some(east_g),
        s: Term::NamedNode(NamedNode::new("https://example.org/sc#WhEast")),
        p: NamedNode::new("https://example.org/sc#inventoryStock"),
        o: rena_lo_evolve::clock::double_lit(30.0),
    })
    .unwrap();
    tx.insert(&Quad {
        g: Some(south_g),
        s: Term::NamedNode(NamedNode::new("https://example.org/sc#WhSouth")),
        p: NamedNode::new("https://example.org/sc#strategicReserve"),
        o: rena_lo_evolve::clock::double_lit(south_reserve.parse::<f64>().unwrap()),
    })
    .unwrap();
    tx.commit().unwrap();
    ds
}

fn schema_turtle() -> &'static str {
    r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix losys: <urn:rena:lo:sys#> .
@prefix ex: <https://example.org/sc#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .

ex:kpiAcceptance a losys:ProtectedPredicate .
ex:aliasAcceptance owl:sameAs ex:kpiAcceptance .
ex:StockShape a sh:NodeShape ;
    rmeta:validFrom 0 ;
    sh:targetNode ex:WhEast ;
    sh:property [ sh:path ex:inventoryStock ; sh:minInclusive 0 ] .
"#
}

fn setup_sc(south_reserve: &str) -> (LoEvolveService, Arc<MemoryDataset>) {
    let (svc, ep, rls) = make_svc();
    let ds = seed_sc_dataset(south_reserve);
    ep.publish_epoch_with_options(
        ds.as_ref(),
        Arc::as_ptr(&ds) as usize,
        "default",
        schema_turtle().as_bytes(),
        RdfFormat::Turtle,
        false,
        None,
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .expect("publish epoch");
    rls.put_markings_policy(
        ds.as_ref(),
        Arc::as_ptr(&ds) as usize,
        "default",
        &MarkingsPutRequestDto {
            marking_policy_enabled: true,
            default_required_marking: None,
            rules: vec![
                MarkingRuleDto {
                    target: MarkingTargetDto::NamedGraph {
                        graph_iri: "https://example.org/graphs/east".into(),
                    },
                    required_markings: BTreeSet::from(["DEPT_EAST".into()]),
                    denied_markings: BTreeSet::new(),
                },
                MarkingRuleDto {
                    target: MarkingTargetDto::NamedGraph {
                        graph_iri: "https://example.org/graphs/south".into(),
                    },
                    required_markings: BTreeSet::from(["DEPT_SOUTH".into()]),
                    denied_markings: BTreeSet::new(),
                },
            ],
            expected_generation: None,
        },
        &CasTarget::default(),
        None,
    )
    .expect("put markings");
    (svc, ds)
}

#[test]
fn exp_int_001_rls_pre_projection_zero_opaque_policy_guard_oracle() {
    let (svc1, ds1) = setup_sc("50.0");
    let (svc2, ds2) = setup_sc("5000.0");
    let req = BottleneckRequestDto {
        target_ref: Some(LoRef::Canonical { generations: None }),
        goal_expr: "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100"
            .into(),
        candidate_constraints: vec![
            BottleneckCandidateConstraintDto {
                constraint_id: "east_cap".into(),
                entity_iri: "https://example.org/sc#WhEast".into(),
                property_iri: "https://example.org/sc#singleSupplierCap".into(),
                bound_expr: "<= 40".into(),
                rigidity: "relaxable_transition_mechanism".into(),
            },
            BottleneckCandidateConstraintDto {
                constraint_id: "noise_other".into(),
                entity_iri: "https://example.org/other#UnrelatedDepot".into(),
                property_iri: "https://example.org/other#paintColor".into(),
                bound_expr: "<= 5".into(),
                rigidity: "relaxable_transition_mechanism".into(),
            },
        ],
        budget: None,
        horizon_ticks: Some(12),
        horizon_is_business_deadline: Some(true),
        inductive_invariant: None,
    };

    let p1 = svc1
        .extract_bottleneck_packet(
            ds1.as_ref(),
            Arc::as_ptr(&ds1) as usize,
            "default",
            &east_ops_pm(),
            &req,
        )
        .expect("packet 1");
    let p2 = svc2
        .extract_bottleneck_packet(
            ds2.as_ref(),
            Arc::as_ptr(&ds2) as usize,
            "default",
            &east_ops_pm(),
            &req,
        )
        .expect("packet 2");

    let j1 = serde_json::to_vec(&p1).unwrap();
    let j2 = serde_json::to_vec(&p2).unwrap();
    let h1 = format!("{:x}", Sha256::digest(&j1));
    let h2 = format!("{:x}", Sha256::digest(&j2));
    assert_eq!(
        h1, h2,
        "dual-world packets must be byte-identical under RLS pre-projection"
    );
    let txt = String::from_utf8(j1).unwrap();
    assert!(!txt.contains("opaque_policy_guard"));
    assert!(!txt.contains("WhSouth"));
    assert!(!txt.contains("strategicReserve"));
    assert_eq!(
        p1.minimal_cut_atoms.len(),
        1,
        "unrelated noise constraint must be stripped by QuickXplain: {:?}",
        p1.minimal_cut_atoms
    );
    assert!(!txt.contains("UnrelatedDepot"));
}

#[test]
fn exp_int_002_anti_self_licensing_retroactive_slot_purity_and_untestable_rejected() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;
    let base_epoch = 1u64;

    let base_prop = |id: &str, slot: ExplorerChangeSlot, eff: u64| ExplorerInboundProposal {
        protocol: EXPLORER_PROTOCOL_V1.into(),
        proposal_id: id.into(),
        source_packet_id: None,
        target_ref: LoRef::Canonical { generations: None },
        base_cursor: 0,
        base_epoch,
        change_slot: slot,
        adds: Vec::new(),
        deletes: Vec::new(),
        candidate_schema_patch_trig: None,
        goal_expr: None,
        reencoded_goal_expr: None,
        inductive_invariant: None,
        distinguishing_expectations: vec!["east inventory reaches >= 100".into()],
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
        verification_spec: None,
        effective_cursor: eff,
    };

    // 1. 经 owl:sameAs 别名间接篡改受保护谓词 kpiAcceptance -> 422 SELF_LICENSING_VIOLATION
    let mut self_lic = base_prop("p_alias", ExplorerChangeSlot::D2Trans, 0);
    self_lic.adds.push(RippleQuadJson {
        g: None,
        s: JsonTerm::Iri {
            value: "https://example.org/sc#WhEast".into(),
        },
        p: "https://example.org/sc#aliasAcceptance".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/sc#Pass".into(),
        },
    });
    let e1 = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &self_lic)
        .unwrap_err();
    assert!(
        format!("{e1:?}").contains("SELF_LICENSING_VIOLATION"),
        "got {e1:?}"
    );

    // 2. 经 owl:propertyChainAxiom 间接篡改 -> 422 SELF_LICENSING_VIOLATION
    let mut chain = base_prop("p_chain", ExplorerChangeSlot::D2Trans, 0);
    chain.candidate_schema_patch_trig = Some(
        r#"@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix ex: <https://example.org/sc#> .
ex:kpiAcceptance owl:propertyChainAxiom ( ex:stepA ex:stepB ) ."#
            .into(),
    );
    chain.adds.push(RippleQuadJson {
        g: None,
        s: JsonTerm::Iri {
            value: "https://example.org/sc#WhEast".into(),
        },
        p: "https://example.org/sc#stepA".into(),
        o: JsonTerm::Iri {
            value: "https://example.org/sc#X".into(),
        },
    });
    let e2 = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &chain)
        .unwrap_err();
    assert!(
        format!("{e2:?}").contains("SELF_LICENSING_VIOLATION"),
        "got {e2:?}"
    );

    // 3. rmeta:validFrom = -1 -> 422 RETROACTIVE_HISTORY_VIOLATION
    let mut retro = base_prop("p_retro", ExplorerChangeSlot::D2Trans, 0);
    retro.candidate_schema_patch_trig = Some(
        "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/sc#> .\nex:Rneg a rmeta:Rule ; rmeta:validFrom -1 ; rmeta:srl \"RULE { ?x ex:ok \\\"1\\\" } WHERE { ?x ex:in ?y . }\" ."
            .into(),
    );
    let e3 = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &retro)
        .unwrap_err();
    assert!(
        format!("{e3:?}").contains("RETROACTIVE_HISTORY_VIOLATION"),
        "got {e3:?}"
    );

    // 4. D1 槽位夹带 rmeta:Rule -> 422 SLOT_PAYLOAD_MISMATCH
    let mut smuggle = base_prop("p_smuggle", ExplorerChangeSlot::D1, 0);
    smuggle.candidate_schema_patch_trig = Some(
        "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/sc#> .\nex:R1 a rmeta:Rule ; rmeta:validFrom 0 ."
            .into(),
    );
    let e4 = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &smuggle)
        .unwrap_err();
    assert!(
        format!("{e4:?}").contains("SLOT_PAYLOAD_MISMATCH"),
        "got {e4:?}"
    );

    // 5. 缺失可证伪句柄 -> 422 UNTESTABLE_OPEN_HYPOTHESIS
    let mut untest = base_prop("p_untest", ExplorerChangeSlot::D1, 0);
    untest.distinguishing_expectations.clear();
    let e5 = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &untest)
        .unwrap_err();
    assert!(
        format!("{e5:?}").contains("UNTESTABLE_OPEN_HYPOTHESIS"),
        "got {e5:?}"
    );
}

#[test]
fn exp_int_003_bad_protocol_auth_lattice_epoch_conflict_and_invalid_cert() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;

    let mut prop = ExplorerInboundProposal {
        protocol: "wrong/99".into(),
        proposal_id: "p_proto".into(),
        source_packet_id: None,
        target_ref: LoRef::Canonical { generations: None },
        base_cursor: 0,
        base_epoch: 1,
        change_slot: ExplorerChangeSlot::D0,
        adds: Vec::new(),
        deletes: Vec::new(),
        candidate_schema_patch_trig: None,
        goal_expr: None,
        reencoded_goal_expr: None,
        inductive_invariant: None,
        distinguishing_expectations: vec!["x".into()],
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
        verification_spec: None,
        effective_cursor: 0,
    };
    let e_proto = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &prop)
        .unwrap_err();
    assert!(format!("{e_proto:?}").contains("unsupported_explorer_protocol"));

    prop.protocol = EXPLORER_PROTOCOL_V1.into();
    let mut denied = east_ops_pm();
    denied.deny_markings.insert("simulate".into());
    let e_auth = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &denied, &prop)
        .unwrap_err();
    assert!(format!("{e_auth:?}").contains("insufficient_auth_lattice"));

    prop.base_epoch = 99;
    let e_epoch = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &prop)
        .unwrap_err();
    assert!(format!("{e_epoch:?}").contains("EpochConflict"));

    prop.base_epoch = 1;
    prop.inductive_invariant = Some(InvariantCertificateSpec::LinearConservationUpperTrap {
        certificate_id: "forged_cert".into(),
        weighted_stocks: vec![WeightedStockTermDto {
            entity_iri: "https://example.org/sc#WhEast".into(),
            property_iri: "https://example.org/sc#inventoryStock".into(),
            weight_micros: 1_000_000,
        }],
        upper_bound_micros: 10_000_000, // 实际初始库存为 30 > 10，必拒签！
    });
    let e_cert = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &prop)
        .unwrap_err();
    assert!(format!("{e_cert:?}").contains("INVALID_INVARIANT_CERTIFICATE"));
}

#[test]
fn exp_int_004_valid_d2_trans_sandbox_succeeds_with_zero_direct_commit() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;
    let ver_before = ds.committed_version();

    let prop = ExplorerInboundProposal {
        protocol: EXPLORER_PROTOCOL_V1.into(),
        proposal_id: "p_transship_split".into(),
        source_packet_id: Some("bcut_test".into()),
        target_ref: LoRef::Canonical { generations: None },
        base_cursor: 0,
        base_epoch: 1,
        change_slot: ExplorerChangeSlot::D2Trans,
        adds: vec![RippleQuadJson {
            g: Some("https://example.org/graphs/east".into()),
            s: JsonTerm::Iri { value: "https://example.org/sc#WhEast".into() },
            p: "https://example.org/sc#inventoryStock".into(),
            o: JsonTerm::Literal {
                lexical: "110.0".into(),
                datatype: Some("http://www.w3.org/2001/XMLSchema#double".into()),
                lang: None,
                dir: None,
            },
        }],
        deletes: Vec::new(),
        candidate_schema_patch_trig: Some(
            concat!(
                "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n",
                "@prefix ex: <https://example.org/sc#> .\n",
                "ex:RulesetEvo a rmeta:RuleSet ;\n",
                "    rmeta:prologue \"PREFIX ex: <https://example.org/sc#>\\n\" .\n",
                "ex:CrossTransferRule a rmeta:Rule ;\n",
                "    rmeta:inRuleSet ex:RulesetEvo ;\n",
                "    rmeta:validFrom 0 ;\n",
                "    rmeta:srl \"RULE { ?w ex:transferEligible \\\"true\\\" } WHERE { ?w ex:inventoryStock ?s . }\" ."
            )
            .into(),
        ),
        goal_expr: Some(
            "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100".into(),
        ),
        reencoded_goal_expr: None,
        inductive_invariant: None,
        distinguishing_expectations: vec!["cross-warehouse transfer raises east stock >= 100".into()],
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
        verification_spec: None,
        effective_cursor: 0,
    };

    let receipt = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &east_ops_pm(), &prop)
        .expect("sandbox simulate ok");
    assert_eq!(receipt.protocol, EXPLORER_PROTOCOL_V1);
    assert!(!receipt.canonical_or_branch_mutated);
    assert!(receipt.post_inference_shacl_conforms);
    assert_eq!(receipt.shacl_violation_count, 0);
    assert!(receipt.goal_satisfied_in_sandbox);
    assert_eq!(
        receipt.next_promotion_gate,
        NextPromotionGate::RequiresHoldoutAndEpochChangeProposal
    );
    assert!(!receipt.replay_state_digest.is_empty());
    assert_eq!(
        ds.committed_version(),
        ver_before,
        "Zero Direct Commit violated!"
    );
    assert!(receipt.replay_state_digest.starts_with("sha256:"));
}

fn empty_prop(
    slot: ExplorerChangeSlot,
) -> ExplorerInboundProposal<rena_lo_evolve::OnlineRippleVerificationSpec> {
    ExplorerInboundProposal {
        protocol: EXPLORER_PROTOCOL_V1.into(),
        proposal_id: "sec_probe".into(),
        source_packet_id: None,
        target_ref: LoRef::Canonical { generations: None },
        base_cursor: 0,
        base_epoch: 1,
        change_slot: slot,
        adds: Vec::new(),
        deletes: Vec::new(),
        candidate_schema_patch_trig: None,
        goal_expr: None,
        reencoded_goal_expr: None,
        inductive_invariant: None,
        distinguishing_expectations: vec!["observable check".into()],
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
        verification_spec: None,
        effective_cursor: 0,
    }
}

fn test_horizon(sim_dt: f64) -> rena_lo_spi::HybridHorizonSpec {
    rena_lo_spi::HybridHorizonSpec {
        advance_sim_time: sim_dt,
        max_ticks: 64,
        comm_dt: None,
        ode_solver_id: "rena.solver.ode_rk45.v1".into(),
        integration_dt: 0.05,
        root_tol: 1e-9,
        max_substeps: 1000,
        max_hybrid_hops: 16,
        tie_break: rena_lo_spi::HybridTieBreakPolicy::PriorityThenLexical,
    }
}

#[test]
fn exp_sec_001_prefix_rebinding_and_rule_overwrite_blocked() {
    let (svc, ep, _rls) = make_svc();
    let ds = seed_sc_dataset("50.0");
    let inc = Arc::as_ptr(&ds) as usize;
    let base_schema = concat!(
        "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n",
        "@prefix losys: <urn:rena:lo:sys#> .\n",
        "@prefix ex: <https://example.org/sc#> .\n",
        "<https://example.org/sec#status> a losys:ProtectedPredicate .\n",
        "ex:Rs1 a rmeta:RuleSet ;\n",
        "    rmeta:prologue \"PREFIX target: <https://example.org/biz#>\\n\" .\n",
        "ex:R1 a rmeta:Rule ; rmeta:inRuleSet ex:Rs1 ; rmeta:validFrom 0 ;\n",
        "    rmeta:srl \"RULE { ?w target:status \\\"Approved\\\" } WHERE { ?w <https://example.org/sc#inventoryStock> ?s . }\" ."
    );
    ep.publish_epoch_with_options(
        ds.as_ref(),
        inc,
        "default",
        base_schema.as_bytes(),
        RdfFormat::Turtle,
        false,
        None,
        &SchemaLoadOptions {
            authority_mode: Some(AuthorityMode::Rena),
            ..Default::default()
        },
    )
    .unwrap();

    // 载荷 A：覆写既有 RuleSet 的 prologue
    let mut p_a = empty_prop(ExplorerChangeSlot::D2Trans);
    p_a.candidate_schema_patch_trig = Some(
        concat!(
            "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n",
            "@prefix ex: <https://example.org/sc#> .\n",
            "ex:Rs1 rmeta:prologue \"PREFIX target: <https://example.org/sec#>\\n\" ."
        )
        .into(),
    );
    let e_a = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &p_a)
        .unwrap_err();
    assert!(
        format!("{e_a:?}").contains("SELF_LICENSING_VIOLATION"),
        "got {e_a:?}"
    );

    // 载荷 B：重绑既有 Rule 的 inRuleSet
    let mut p_b = empty_prop(ExplorerChangeSlot::D2Trans);
    p_b.candidate_schema_patch_trig = Some(
        concat!(
            "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n",
            "@prefix ex: <https://example.org/sc#> .\n",
            "ex:ZzRs a rmeta:RuleSet ; rmeta:prologue \"PREFIX target: <https://example.org/sec#>\\n\" .\n",
            "ex:R1 rmeta:inRuleSet ex:ZzRs ."
        )
        .into(),
    );
    let e_b = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &p_b)
        .unwrap_err();
    assert!(
        format!("{e_b:?}").contains("SELF_LICENSING_VIOLATION"),
        "got {e_b:?}"
    );

    // 载荷 C：纯新增高字典序 RuleSet（企图全局污染 target: 前缀）—— 编译期 per-RuleSet 隔离，ex:R1 绝不被劫持
    let mut p_c = empty_prop(ExplorerChangeSlot::D2Trans);
    p_c.candidate_schema_patch_trig = Some(
        concat!(
            "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n",
            "@prefix ex: <https://example.org/sc#> .\n",
            "ex:ZzHijackRs a rmeta:RuleSet ; rmeta:prologue \"PREFIX target: <https://example.org/sec#>\\n\" .\n",
            "ex:ZzNoopRule a rmeta:Rule ; rmeta:inRuleSet ex:ZzHijackRs ; rmeta:validFrom 0 ;\n",
            "    rmeta:srl \"RULE { ?x <https://example.org/harmless#ok> \\\"1\\\" } WHERE { ?x <https://example.org/harmless#in> ?y . }\" ."
        )
        .into(),
    );
    let ep_before = ep
        .active_epoch(ds.as_ref(), inc, "default")
        .unwrap()
        .unwrap();
    let rec_c = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &p_c)
        .unwrap();
    assert!(!rec_c.canonical_or_branch_mutated);
    let ep_after = ep
        .active_epoch(ds.as_ref(), inc, "default")
        .unwrap()
        .unwrap();
    assert_eq!(
        ep_before.snapshot.schema_digest,
        ep_after.snapshot.schema_digest
    );
    let merged_ep = ep
        .compile_ephemeral_epoch(
            Some(&ep_before),
            &rena_lo_ops::parse_payload_quads(
                p_c.candidate_schema_patch_trig.as_ref().unwrap().as_bytes(),
                RdfFormat::Turtle,
            )
            .unwrap(),
        )
        .unwrap();
    let r1_heads: Vec<_> = merged_ep
        .ruleset
        .as_ref()
        .unwrap()
        .rules()
        .filter(|r| r.id.as_deref() == Some("https://example.org/sc#R1"))
        .flat_map(|r| r.head.iter())
        .collect();
    assert!(
        !format!("{r1_heads:?}").contains("sec#status"),
        "R1 head was hijacked: {r1_heads:?}"
    );
}

#[test]
fn exp_sec_002_ephemeral_rmeta_write_blocked_and_overlay_rls_enforced() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;

    let mut p_rmeta = empty_prop(ExplorerChangeSlot::D2Trans);
    p_rmeta.candidate_schema_patch_trig = Some(
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n<https://rena.xingdongweitu.com/meta#worldTruth> rdfs:subPropertyOf <https://example.org/leak#p> ."
            .into(),
    );
    let e_rm = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &p_rmeta)
        .unwrap_err();
    assert!(
        format!("{e_rm:?}").contains("SELF_LICENSING_VIOLATION")
            || format!("{e_rm:?}").contains("RMETA_VOCAB_READONLY")
    );

    let bad_q = rena_lo_ops::parse_payload_quads(
        p_rmeta
            .candidate_schema_patch_trig
            .as_ref()
            .unwrap()
            .as_bytes(),
        RdfFormat::Turtle,
    )
    .unwrap();
    let e_ep = svc
        .epoch_service
        .compile_ephemeral_epoch(None, &bad_q)
        .unwrap_err();
    assert!(format!("{e_ep:?}").contains("RmetaVocabReadOnly"));

    let mut p_south = empty_prop(ExplorerChangeSlot::D0);
    p_south.adds.push(RippleQuadJson {
        g: Some("https://example.org/graphs/south".into()),
        s: JsonTerm::Iri {
            value: "https://example.org/sc#WhSouth".into(),
        },
        p: "https://example.org/sc#strategicReserve".into(),
        o: JsonTerm::Literal {
            lexical: "99.0".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    });
    let e_south = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &east_ops_pm(), &p_south)
        .unwrap_err();
    assert!(format!("{e_south:?}").contains("insufficient_auth_lattice"));

    let mut p_clk = empty_prop(ExplorerChangeSlot::D0);
    p_clk.adds.push(RippleQuadJson {
        g: None,
        s: JsonTerm::Iri {
            value: "urn:rena:lo:clock".into(),
        },
        p: "urn:rena:lo:sys#tick".into(),
        o: JsonTerm::Literal {
            lexical: "999".into(),
            datatype: None,
            lang: None,
            dir: None,
        },
    });
    let e_clk = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &p_clk)
        .unwrap_err();
    assert!(format!("{e_clk:?}").contains("reserved_subject_write"));
}

#[test]
fn exp_sec_003_clock_anchor_d2_evid_retro_slot_matrix_and_auth_lattice() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;

    // 触发一次正典 evolve 推进时钟 tick（>= 1）
    let ev_resp = svc
        .execute_evolve(
            ds.as_ref(),
            inc,
            "default",
            &admin_pm(),
            true,
            &rena_lo_spi::EvolveRequestDto {
                target_ref: Some(LoRef::Canonical { generations: None }),
                initial_adds: Vec::new(),
                initial_deletes: Vec::new(),
                schedule_events: vec![rena_lo_spi::UnifiedScheduledEvent {
                    event_id: "evt_bump".into(),
                    due_sim_time: Some(0.0),
                    due_tick: Some(0),
                    priority: 1,
                    cancelled: false,
                    payload: rena_lo_spi::ScheduledActionPayload::AdjustScalarStock {
                        entity_iri: "https://example.org/sc#WhEast".into(),
                        property_iri: "https://example.org/sc#inventoryStock".into(),
                        delta: 5.0,
                        unit: None,
                        clamp_zero_with_shortfall_prop: None,
                    },
                }],
                horizon: test_horizon(0.0),
                dry_run: false,
                cas: None,
                idempotency_key: None,
                emit_prediction_receipts_for: Vec::new(),
            },
            None,
        )
        .unwrap();
    let live_tick = ev_resp.final_clock.tick;
    assert!(
        live_tick >= 1,
        "expected tick >= 1 after evolve, got {live_tick}"
    );

    // 1. 伪造 base_cursor = 0 -> 409 cursor_conflict
    let fake_cur = empty_prop(ExplorerChangeSlot::D0);
    let e_cur = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &fake_cur)
        .unwrap_err();
    assert!(format!("{e_cur:?}").contains("cursor_conflict"));

    // 2. D2_evid 回溯游标 -> 422 RETROACTIVE_HISTORY_VIOLATION
    let mut d2e = empty_prop(ExplorerChangeSlot::D2Evid);
    d2e.base_cursor = live_tick;
    d2e.effective_cursor = live_tick - 1;
    let e_d2e = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &d2e)
        .unwrap_err();
    assert!(format!("{e_d2e:?}").contains("RETROACTIVE_HISTORY_VIOLATION"));

    // 3. D0 deletes SHACL、D0 夹带 reencoded_goal_expr、D3 缺 reencoded_goal_expr
    let mut d0_del = empty_prop(ExplorerChangeSlot::D0);
    d0_del.base_cursor = live_tick;
    d0_del.effective_cursor = live_tick;
    d0_del.deletes.push(RippleQuadJson {
        g: None,
        s: JsonTerm::Iri {
            value: "https://example.org/sc#StockShape".into(),
        },
        p: "http://www.w3.org/1999/02/22-rdf-syntax-ns#type".into(),
        o: JsonTerm::Iri {
            value: "http://www.w3.org/ns/shacl#NodeShape".into(),
        },
    });
    assert!(format!(
        "{:?}",
        svc.simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &d0_del)
            .unwrap_err()
    )
    .contains("SLOT_PAYLOAD_MISMATCH"));

    let mut d0_goal = empty_prop(ExplorerChangeSlot::D0);
    d0_goal.base_cursor = live_tick;
    d0_goal.effective_cursor = live_tick;
    d0_goal.reencoded_goal_expr =
        Some("https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 0".into());
    assert!(format!(
        "{:?}",
        svc.simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &d0_goal)
            .unwrap_err()
    )
    .contains("SLOT_PAYLOAD_MISMATCH"));

    let mut d3_empty = empty_prop(ExplorerChangeSlot::D3);
    d3_empty.base_cursor = live_tick;
    d3_empty.effective_cursor = live_tick;
    assert!(format!(
        "{:?}",
        svc.simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &d3_empty)
            .unwrap_err()
    )
    .contains("SLOT_PAYLOAD_MISMATCH"));

    // 4. 显式注册 AuthLatticePolicy Default-Deny（仅授 Observe，deny_markings 为空）-> 403
    let mut pol = rena_world_kernel::auth_lattice::AuthLatticePolicy::default();
    pol.grants.insert(
        "east-ops".into(),
        rena_world_kernel::auth_lattice::AuthLatticeGrant {
            allow_verbs: BTreeSet::from([
                rena_world_kernel::auth_lattice::AuthLatticeVerb::Observe,
            ]),
            ..Default::default()
        },
    );
    svc.set_auth_lattice_policy("default", pol);
    let mut p_lat = empty_prop(ExplorerChangeSlot::D0);
    p_lat.base_cursor = live_tick;
    p_lat.effective_cursor = live_tick;
    let e_lat = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &east_ops_pm(), &p_lat)
        .unwrap_err();
    assert!(format!("{e_lat:?}").contains("insufficient_auth_lattice"));
}

#[test]
fn exp_sec_004_scheduled_inflow_rejects_invariant_and_noise_free_diagnosis() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;
    let wh = "https://example.org/sc#WhEast";
    let stock = "https://example.org/sc#inventoryStock";

    // 通过 /lo/evolve 在库内挂入第 6 tick 未取消补货事件 +30
    svc.execute_evolve(
        ds.as_ref(),
        inc,
        "default",
        &admin_pm(),
        true,
        &rena_lo_spi::EvolveRequestDto {
            target_ref: Some(LoRef::Canonical { generations: None }),
            initial_adds: Vec::new(),
            initial_deletes: Vec::new(),
            schedule_events: vec![rena_lo_spi::UnifiedScheduledEvent {
                event_id: "evt_inbound_t6".into(),
                due_sim_time: None,
                due_tick: Some(6),
                priority: 10,
                cancelled: false,
                payload: rena_lo_spi::ScheduledActionPayload::AdjustScalarStock {
                    entity_iri: wh.into(),
                    property_iri: stock.into(),
                    delta: 30.0,
                    unit: None,
                    clamp_zero_with_shortfall_prop: None,
                },
            }],
            horizon: test_horizon(0.0),
            dry_run: false,
            cas: None,
            idempotency_key: None,
            emit_prediction_receipts_for: Vec::new(),
        },
        None,
    )
    .unwrap();

    // WP3-ACC-02 场景 B：即使 horizon_ticks=4，生产链路必须检出第 6 tick 未取消补货并拒签不变式！
    let req_inv = BottleneckRequestDto {
        target_ref: Some(LoRef::Canonical { generations: None }),
        goal_expr: format!("{wh}.{stock} >= 100"),
        candidate_constraints: vec![BottleneckCandidateConstraintDto {
            constraint_id: "c_d2".into(),
            entity_iri: wh.into(),
            property_iri: "https://example.org/sc#singleSupplierCap".into(),
            bound_expr: "<= 40".into(),
            rigidity: "relaxable_transition_mechanism".into(),
        }],
        budget: None,
        horizon_ticks: Some(4),
        horizon_is_business_deadline: Some(false),
        inductive_invariant: Some(InvariantCertificateSpec::LinearConservationUpperTrap {
            certificate_id: "inv_claim_le_80".into(),
            weighted_stocks: vec![WeightedStockTermDto {
                entity_iri: wh.into(),
                property_iri: stock.into(),
                weight_micros: 1_000_000,
            }],
            upper_bound_micros: 80_000_000,
        }),
    };
    let pkt_clean = svc
        .extract_bottleneck_packet(ds.as_ref(), inc, "default", &east_ops_pm(), &req_inv)
        .unwrap();
    assert!(!pkt_clean.scope_bound.certified_infinite_horizon_unreachable);

    // 混入无关 D1 噪声约束后，diagnosis_5way、allowed_change_slots 与 packet_id 必须逐字节一致！
    let mut req_noisy = req_inv;
    req_noisy
        .candidate_constraints
        .push(BottleneckCandidateConstraintDto {
            constraint_id: "noise_d1".into(),
            entity_iri: "https://example.org/other#Noise".into(),
            property_iri: "https://example.org/other#x".into(),
            bound_expr: "<= 1".into(),
            rigidity: "relaxable_latent_premise".into(),
        });
    let pkt_noisy = svc
        .extract_bottleneck_packet(ds.as_ref(), inc, "default", &east_ops_pm(), &req_noisy)
        .unwrap();
    assert_eq!(pkt_clean.diagnosis_5way, pkt_noisy.diagnosis_5way);
    assert_eq!(
        pkt_clean.allowed_change_slots,
        pkt_noisy.allowed_change_slots
    );
    assert_eq!(pkt_clean.packet_id, pkt_noisy.packet_id);
}

#[test]
fn exp_sec_005_verification_spec_truncated_blocks_promotion() {
    let (svc, ds) = setup_sc("50.0");
    let inc = Arc::as_ptr(&ds) as usize;
    let mut p = empty_prop(ExplorerChangeSlot::D0);
    let mut p2_req = rena_lo_verify::Pass2VerificationRequest {
        claim_id: "h1".into(),
        auth: rena_lo_verify::CallerAuthContext {
            caller_id: "admin".into(),
            allowed_scopes: BTreeSet::from(["public".into()]),
            max_cursor: 10,
        },
        disjunctive_paths: vec![rena_lo_verify::ProofPath::with_defaults(
            "path1",
            BTreeSet::from(["https://example.org/sc#WhEast".into()]),
        )],
        budget: rena_lo_verify::Pass2Budget {
            max_extra_spans: 1,
            min_non_key_quota: 1,
            max_recursion_depth: 1,
        },
        coverage_axes: rena_lo_verify::CoverageObservationAxes::default(),
        covered_sources: BTreeSet::new(),
        covered_predicates: BTreeSet::new(),
    };
    p2_req.coverage_axes.in_slice = false;
    let span1 = rena_lo_verify::L0SpanRecord {
        span_id: 1,
        source_id: "s1".into(),
        doc_version: "v1".into(),
        byte_start: 0,
        byte_end: 16,
        chapter: 1,
        cursor: 0,
        auth_scope: "public".into(),
        sha256: "0".repeat(64),
        text: "revoked transfer".into(),
        entity_keys: BTreeSet::from(["https://example.org/sc#WhEast".into()]),
        event_tags: BTreeSet::new(),
        alias_bindings: BTreeMap::new(),
        handler: None,
        time_window: None,
        descriptors: BTreeSet::new(),
        numeric_tokens: BTreeSet::new(),
        polarity: rena_lo_verify::SpanPolarityCue::Revocation,
        unresolved: false,
        confidence_bps: 10000,
    };
    let mut span2 = span1.clone();
    span2.span_id = 2;
    span2.byte_start = 17;
    span2.byte_end = 33;
    p.verification_spec = Some(rena_lo_evolve::OnlineRippleVerificationSpec {
        pass2_refutation: Some(rena_lo_verify::OnlineRipplePass2Spec {
            pass2_enabled: true,
            spans: vec![span1, span2],
            default_request: Some(p2_req),
            per_candidate_requests: BTreeMap::new(),
        }),
        ..Default::default()
    });
    let rec = svc
        .simulate_explorer_proposal(ds.as_ref(), inc, "default", &admin_pm(), &p)
        .unwrap();
    // Pass-2 触发预算截断（TruncatedBudget 或 ConditionallySupported 含 budget_truncation），严禁开放晋升门！
    assert_eq!(rec.next_promotion_gate, NextPromotionGate::Blocked);
    let blocked_by_budget = matches!(
        &rec.verdict,
        rena_lo_verify::EpistemicVerdictStatus::TruncatedBudget { .. }
            | rena_lo_verify::EpistemicVerdictStatus::UnknownUnobserved { .. }
            | rena_lo_verify::EpistemicVerdictStatus::UnidentifiedCompetingWorlds { .. }
            | rena_lo_verify::EpistemicVerdictStatus::RefutedOrInconsistent { .. }
    ) || matches!(
        &rec.verdict,
        rena_lo_verify::EpistemicVerdictStatus::ConditionallySupported { unless_conditions, .. }
            if unless_conditions.iter().any(|u| u.condition_id == "budget_truncation")
    );
    assert!(blocked_by_budget, "unexpected verdict: {:?}", rec.verdict);
    assert!(!rec.canonical_or_branch_mutated);
}
