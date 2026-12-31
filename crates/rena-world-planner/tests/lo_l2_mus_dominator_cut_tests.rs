// 覆盖:§causal-execution#RENA-CE-L2-03 MUS-L1-001..006 (T-06)

use rena_lo_spi::explorer::{
    InvariantCertificateSpec, MinimalityGuarantee, UnsatDiagnosis5Way, WeightedStockTermDto,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_planner::bottleneck::{check_static_unreachability, summarize_world_bottleneck};
use rena_world_planner::explorer_helpers::{eval_goal_on_quads, SemanticConstraintOracle};
use rena_world_planner::hypergraph_cut::{
    build_world_hypergraph, compute_dominator_cut, AndEdge, AndOrHypergraph, BottleneckAtomKey,
    BottleneckCutBudget, BoundPolarity, CutBudgetTrigger, DominatorCutOutcome, OrNode,
    RigidityTier,
};
use rena_world_planner::mus_quickxplain::{
    extract_deterministic_mus, FeasibilityOracle, MusSearchVerdict, TruncationAbort,
};
use rena_world_planner::unsat_diagnosis::{
    classify_unsat_5way, verify_inductive_invariant, FlowEdgeSpec, InvariantCheckContext,
    ScheduledInflowEvent,
};
use rena_world_spi::{
    ActionSchema, FlowEndpoint, FlowTemplate, GraphEffect, MechanismBundle, PrefixMap, WorldView,
};
use std::collections::{BTreeMap, BTreeSet};

struct SimpleView {
    world_id: String,
    branch_id: String,
    head: String,
    prefixes: PrefixMap,
    quads: Vec<Quad>,
}

impl WorldView for SimpleView {
    fn world_id(&self) -> &rena_world_spi::WorldId {
        &self.world_id
    }
    fn branch_id(&self) -> &rena_world_spi::BranchId {
        &self.branch_id
    }
    fn head_digest(&self) -> &rena_world_spi::HeadDigest {
        &self.head
    }
    fn current_time(&self) -> f64 {
        0.0
    }
    fn prefixes(&self) -> &PrefixMap {
        &self.prefixes
    }
    fn mechanisms(&self) -> Option<&MechanismBundle> {
        None
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.quads.clone()
    }
    fn entities_of_type(&self, _rdf_type_iri: &str) -> Vec<String> {
        Vec::new()
    }
    fn object_values(&self, _subject_iri: &str, _predicate_iri: &str) -> Vec<Term> {
        Vec::new()
    }
    fn cognition_for(
        &self,
        _actor: &rena_world_spi::ActorId,
    ) -> Vec<rena_world_spi::CognitionAssertion> {
        Vec::new()
    }
    fn events(&self) -> Vec<rena_world_spi::CommittedEvent> {
        Vec::new()
    }
    fn threshold_states(&self) -> BTreeMap<String, rena_world_spi::ThresholdState> {
        BTreeMap::new()
    }
    fn continuous_snapshot(
        &self,
        _tracked: &[rena_world_spi::StockKey],
    ) -> rena_world_spi::ContinuousSnapshot {
        rena_world_spi::ContinuousSnapshot {
            time: 0.0,
            stocks: BTreeMap::new(),
            threshold_states: BTreeMap::new(),
        }
    }
}

fn double_lit(v: f64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#double")),
        lang: None,
        dir: None,
    })
}

fn res_atom(entity: &str, prop: &str, pol: BoundPolarity, bp: i128) -> BottleneckAtomKey {
    BottleneckAtomKey::ResourceBound {
        entity_iri: entity.into(),
        stock_predicate_iri: prop.into(),
        bound_kind: pol,
        bound_value_bp: bp,
        unit_iri: None,
    }
}

fn action_guard(schema_iri: &str, idx: u32, expr: &str) -> BottleneckAtomKey {
    BottleneckAtomKey::ActionPreconditionGuard {
        action_schema_iri: schema_iri.into(),
        guard_index: idx,
        canonical_expr: expr.into(),
    }
}

type OraclePredicate = Box<dyn Fn(&BTreeSet<u32>) -> Option<String>>;

struct ClosureOracle {
    calls: usize,
    predicate: OraclePredicate,
}

impl FeasibilityOracle for ClosureOracle {
    fn check_feasible(
        &mut self,
        active_indices: &BTreeSet<u32>,
    ) -> Result<Option<String>, TruncationAbort> {
        self.calls += 1;
        Ok((self.predicate)(active_indices))
    }
}

#[test]
fn mus_l1_001_supply_chain_three_constraint_exact_one_minimal_mus() {
    // 候选池含 3 条必需硬阻断约束（索引 0, 2, 4）+ 2 条无关干扰约束（索引 1, 3）。
    let cands = vec![
        (
            res_atom(
                "https://example.org/sc#SupplierAlpha",
                "https://example.org/sc#singleSupplierCap",
                BoundPolarity::UpperBound,
                40_000_000,
            ),
            RigidityTier::RelaxableTransitionMechanism,
        ),
        (
            action_guard("https://example.org/sc#NoiseA", 0, "noise_a == true"),
            RigidityTier::RelaxableLatentPremise,
        ),
        (
            action_guard(
                "https://example.org/sc#ActionCrossWarehouseTransfer",
                0,
                "transshipmentAllowed == false",
            ),
            RigidityTier::RelaxableTransitionMechanism,
        ),
        (
            action_guard("https://example.org/sc#NoiseB", 0, "noise_b == true"),
            RigidityTier::RelaxableLatentPremise,
        ),
        (
            res_atom(
                "https://example.org/sc#RouteOceanStandard",
                "https://example.org/sc#leadTimeTicks",
                BoundPolarity::LowerBound,
                5_000_000,
            ),
            RigidityTier::RelaxableTransitionMechanism,
        ),
    ];

    let mut oracle = ClosureOracle {
        calls: 0,
        predicate: Box::new(|active| {
            // 仅当 {0, 2, 4} 同时激活时才不可行；删掉任一即恢复可行见证。
            if active.contains(&0) && active.contains(&2) && active.contains(&4) {
                None
            } else {
                let sig: Vec<String> = active.iter().map(|i| i.to_string()).collect();
                Some(format!("sha256:witness_excluding_{}", sig.join("_")))
            }
        }),
    };

    let outcome =
        extract_deterministic_mus(&cands, false, &BottleneckCutBudget::default(), &mut oracle);
    assert_eq!(outcome.guarantee, MinimalityGuarantee::ExactOneMinimalMus);
    assert!(outcome.is_verified_one_minimal);
    assert_eq!(
        outcome.verdict,
        MusSearchVerdict::VerifiedOneMinimalCut { cut_size: 3 }
    );
    assert_eq!(outcome.atoms.len(), 3);
    assert!(outcome.atoms.iter().all(|a| a
        .leave_one_out_witness_digest
        .as_deref()
        .is_some_and(|w| !w.is_empty())));
    // 确认无关干扰项未混入
    assert!(outcome.atoms.iter().all(|a| !matches!(
        &a.atom,
        BottleneckAtomKey::ActionPreconditionGuard { action_schema_iri, .. } if action_schema_iri.contains("Noise")
    )));
}

#[test]
fn mus_l1_002_and_or_hypergraph_dominator_cut_and_prealloc_guard() {
    let a_shared = action_guard("urn:ex:shared", 0, "shared_gate == true");
    let a_left = action_guard("urn:ex:left", 0, "left_only == true");
    let a_right = action_guard("urn:ex:right", 0, "right_only == true");
    let a_bg = action_guard("urn:ex:physics", 0, "conservation == true");

    let mut hg = AndOrHypergraph::default();
    let idx_shared = hg.intern_atom(a_shared.clone(), RigidityTier::RelaxableTransitionMechanism);
    let idx_left = hg.intern_atom(a_left, RigidityTier::RelaxableTransitionMechanism);
    let idx_right = hg.intern_atom(a_right, RigidityTier::RelaxableTransitionMechanism);
    let idx_bg = hg.intern_atom(a_bg, RigidityTier::ImmutableBackground);

    let root_or = hg.add_or_node(OrNode {
        label: "goal_or".into(),
        initially_satisfied: false,
        leaf_atom: None,
        incoming_edges: vec![0, 1],
    });
    hg.add_and_edge(AndEdge {
        label: "branch_left".into(),
        prerequisites: Vec::new(),
        own_guards: vec![idx_shared, idx_left, idx_bg],
    });
    hg.add_and_edge(AndEdge {
        label: "branch_right".into(),
        prerequisites: Vec::new(),
        own_guards: vec![idx_shared, idx_right, idx_bg],
    });

    match compute_dominator_cut(&hg, root_or, &BottleneckCutBudget::default()) {
        DominatorCutOutcome::Converged {
            dominator_atoms, ..
        } => {
            // 双分支 OR 取交集，仅保留公共可放松原子 a_shared（排除 left_only / right_only / immutable）。
            assert_eq!(dominator_atoms, vec![a_shared]);
        }
        other => panic!("expected converged dominator cut, got {other:?}"),
    }

    // 预乘积内存护栏：极小 max_alloc_bytes 必须在分配前返回 TruncatedBudget(MaxAllocBytes)。
    let tiny = BottleneckCutBudget {
        max_alloc_bytes: 4,
        ..Default::default()
    };
    match compute_dominator_cut(&hg, root_or, &tiny) {
        DominatorCutOutcome::Truncated(abort) => {
            assert_eq!(
                abort.trigger,
                rena_world_planner::hypergraph_cut::CutBudgetTrigger::MaxAllocBytes
            );
        }
        other => panic!("expected MaxAllocBytes truncation, got {other:?}"),
    }
}

#[test]
fn mus_l1_003_non_monotone_srl_not_fixed_point_reverification_drops_spurious_atom() {
    // 红队 RT-F4-01：非单调三候选 {c1=0, c2=1, c3=2}：
    // - {c2, c3} SAT（若单遍扫描误记 c1 伪见证，会漏删 c1）
    // - {c1, c3} UNSAT（先剔除 c2）
    // - {c3} 单独已 UNSAT（重验时必须清空旧见证并把 c1 一并剔除！）
    let cands = vec![
        (
            action_guard("urn:ex:c1", 0, "c1"),
            RigidityTier::RelaxableTransitionMechanism,
        ),
        (
            action_guard("urn:ex:c2", 0, "c2"),
            RigidityTier::RelaxableTransitionMechanism,
        ),
        (
            action_guard("urn:ex:c3", 0, "c3"),
            RigidityTier::RelaxableTransitionMechanism,
        ),
    ];

    let mut oracle = ClosureOracle {
        calls: 0,
        predicate: Box::new(|active| {
            let has_1 = active.contains(&0);
            let has_2 = active.contains(&1);
            let has_3 = active.contains(&2);
            if !has_3 {
                return Some("wit_no_c3".into());
            }
            if !has_1 && has_2 && has_3 {
                return Some("wit_c2_c3_non_monotone".into());
            }
            None
        }),
    };

    let outcome =
        extract_deterministic_mus(&cands, true, &BottleneckCutBudget::default(), &mut oracle);
    assert!(outcome.is_verified_one_minimal);
    assert_eq!(
        outcome.guarantee,
        MinimalityGuarantee::BoundedEnvelopeIrreducible
    );
    assert_eq!(outcome.atoms.len(), 1);
    assert_eq!(outcome.atoms[0].atom, action_guard("urn:ex:c3", 0, "c3"));
    assert_eq!(
        outcome.atoms[0].leave_one_out_witness_digest.as_deref(),
        Some("wit_no_c3")
    );
}

#[test]
fn mus_l1_004_budget_exhaustion_returns_truncated_upper_bound_core() {
    let cands: Vec<_> = (0..30u32)
        .map(|i| {
            (
                action_guard(&format!("urn:ex:rule_{i:02}"), 0, &format!("g_{i}")),
                RigidityTier::RelaxableTransitionMechanism,
            )
        })
        .collect();
    let mut oracle = ClosureOracle {
        calls: 0,
        predicate: Box::new(|active| {
            if active.len() >= 10 {
                None
            } else {
                Some("wit_small".into())
            }
        }),
    };
    let budget = BottleneckCutBudget {
        max_mus_oracle_calls: 6,
        ..Default::default()
    };
    let outcome = extract_deterministic_mus(&cands, false, &budget, &mut oracle);
    assert!(!outcome.is_verified_one_minimal);
    assert_eq!(
        outcome.guarantee,
        MinimalityGuarantee::UpperBoundConflictCore
    );
    assert!(matches!(
        outcome.verdict,
        MusSearchVerdict::TruncatedBudget(_)
    ));
    assert!(outcome.oracle_calls_used <= 6);
}

#[test]
fn mus_l1_005_linear_conservation_trap_certifies_and_rejects_future_inflow() {
    let stock_pred = "https://example.org/sc#inventoryStock";
    let weights = vec![
        WeightedStockTermDto {
            entity_iri: "https://example.org/sc#WhEast".into(),
            property_iri: stock_pred.into(),
            weight_micros: 1_000_000,
        },
        WeightedStockTermDto {
            entity_iri: "https://example.org/sc#WhSouth".into(),
            property_iri: stock_pred.into(),
            weight_micros: 1_000_000,
        },
        WeightedStockTermDto {
            entity_iri: "https://example.org/sc#TransitDelay3".into(),
            property_iri: stock_pred.into(),
            weight_micros: 1_000_000,
        },
    ];

    let cert = InvariantCertificateSpec::LinearConservationUpperTrap {
        certificate_id: "inv_total_stock_le_80".into(),
        weighted_stocks: weights,
        upper_bound_micros: 80_000_000,
    };

    let mut initial_stocks = BTreeMap::new();
    initial_stocks.insert(
        ("https://example.org/sc#WhEast".into(), stock_pred.into()),
        30_000_000i128,
    );
    initial_stocks.insert(
        ("https://example.org/sc#WhSouth".into(), stock_pred.into()),
        25_000_000i128,
    );
    initial_stocks.insert(
        (
            "https://example.org/sc#TransitDelay3".into(),
            stock_pred.into(),
        ),
        25_000_000i128,
    );

    // 场景 A：总存量含 delay3 stage=80，无外部正向流入，目标要求 WhEast>=60 && WhSouth>=50 (110 > 80)。
    let mut goal_mins = BTreeMap::new();
    goal_mins.insert(
        ("https://example.org/sc#WhEast".into(), stock_pred.into()),
        60_000_000i128,
    );
    goal_mins.insert(
        ("https://example.org/sc#WhSouth".into(), stock_pred.into()),
        50_000_000i128,
    );

    let mut hard_lbs = BTreeMap::new();
    hard_lbs.insert(
        (
            "https://example.org/sc#TransitDelay3".into(),
            stock_pred.into(),
        ),
        0i128,
    );
    let ctx_a = InvariantCheckContext {
        initial_stocks_micros: initial_stocks.clone(),
        goal_lower_bounds_micros: goal_mins.clone(),
        hard_stock_lower_bounds_micros: hard_lbs,
        action_schemas: vec![ActionSchema {
            id: "transfer".into(),
            parameters: Vec::new(),
            preconditions: Vec::new(),
            effects: vec![
                GraphEffect::JumpStock {
                    target: "https://example.org/sc#WhEast".into(),
                    stock: stock_pred.into(),
                    delta: Some(10.0),
                    delta_param: None,
                    delta_factor: None,
                },
                GraphEffect::JumpStock {
                    target: "https://example.org/sc#WhSouth".into(),
                    stock: stock_pred.into(),
                    delta: Some(-10.0),
                    delta_param: None,
                    delta_factor: None,
                },
            ],
            visibility: rena_world_spi::EventVisibility::PublicByExposure,
        }],
        scheduled_inflows: Vec::new(),
        flow_edges: vec![FlowEdgeSpec {
            flow_id: "internal_delay3".into(),
            source: Some(("https://example.org/sc#WhSouth".into(), stock_pred.into())),
            target: Some((
                "https://example.org/sc#TransitDelay3".into(),
                stock_pred.into(),
            )),
            max_rate_micros: 5_000_000,
        }],
        ..Default::default()
    };

    let rep_a = verify_inductive_invariant(&cert, &ctx_a);
    assert!(
        rep_a.verified,
        "counterexamples={:?}",
        rep_a.counterexamples
    );
    assert!(rep_a.init_non_empty_and_entailed);
    assert!(rep_a.transition_inductively_closed);
    assert!(rep_a.goal_mutually_exclusive);
    let (diag_a, _) = classify_unsat_5way(false, Some(&rep_a), false, false, false, false);
    assert_eq!(
        diag_a.primary_branch,
        UnsatDiagnosis5Way::InitialStateUncontrollability
    );
    assert_eq!(
        diag_a.verified_invariant_id.as_deref(),
        Some("inv_total_stock_le_80")
    );

    // 场景 B：第 6 tick 有未取消外部补货 +30，即使搜深 H=4 也必须拒签并归为 EnvelopeClipped！
    let mut ctx_b = ctx_a;
    ctx_b.scheduled_inflows.push(ScheduledInflowEvent {
        event_id: "evt_inbound_t6".into(),
        entity_iri: "https://example.org/sc#WhEast".into(),
        predicate_iri: stock_pred.into(),
        delta_micros: 30_000_000,
        cancelled: false,
    });
    let rep_b = verify_inductive_invariant(&cert, &ctx_b);
    assert!(!rep_b.verified);
    assert!(!rep_b.transition_inductively_closed);
    assert!(rep_b
        .counterexamples
        .iter()
        .any(|c| c.contains("evt_inbound_t6")));
    let (diag_b, _) = classify_unsat_5way(false, Some(&rep_b), true, false, false, false);
    assert_eq!(diag_b.primary_branch, UnsatDiagnosis5Way::EnvelopeClipped);
}

#[test]
fn mus_l1_006_predicate_quotient_traps_and_no_take4_or_local_name_collision() {
    // 1. MonotonePredicateTrap 正反例
    let p_cert = InvariantCertificateSpec::MonotonePredicateTrap {
        certificate_id: "inv_auth_missing".into(),
        forbidden_predicates: BTreeSet::from([(None, "https://example.org/sc#clearance".into())]),
        locked_predicates: BTreeSet::new(),
    };
    let mut p_ctx = InvariantCheckContext::default();
    p_ctx
        .goal_required_positives
        .insert((None, "https://example.org/sc#clearance".into()));
    assert!(verify_inductive_invariant(&p_cert, &p_ctx).verified);

    // 2. FiniteQuotientClosureTrap（> 1024 状态拒签）
    let mut huge = BTreeSet::new();
    for i in 0..1025 {
        huge.insert(vec![format!("s{i}")]);
    }
    let q_cert = InvariantCertificateSpec::FiniteQuotientClosureTrap {
        certificate_id: "inv_too_large".into(),
        projected_properties: vec![("e".into(), "p".into())],
        closed_abstract_states: huge,
    };
    assert!(!verify_inductive_invariant(&q_cert, &InvariantCheckContext::default()).verified);

    // 3. summarize_world_bottleneck 废止 .take(4)：7 条守卫全部保留
    let mut counts = BTreeMap::new();
    for i in 0..7 {
        counts.insert(format!("guard_{i}"), 10 - i);
    }
    let core = summarize_world_bottleneck(
        None,
        None,
        "ex:w.stock >= 100",
        50.0,
        &counts,
        &BTreeMap::new(),
    );
    assert_eq!(
        core.blocked_rules.len(),
        7,
        "must not truncate at 4: {core:?}"
    );

    // 4. 跨命名空间同名本地属性零串扰：ns1#stock 已由 ns1 动作满足，不应被 ns2#stock 混淆
    let mut prefixes = PrefixMap::default();
    prefixes
        .prefixes
        .insert("a".into(), "https://ns-a.example/#".into());
    prefixes
        .prefixes
        .insert("b".into(), "https://ns-b.example/#".into());
    let view = SimpleView {
        world_id: "w".into(),
        branch_id: "main".into(),
        head: "v2:0".into(),
        prefixes,
        quads: vec![Quad::triple(
            Term::NamedNode(NamedNode::new("https://ns-a.example/#Item1")),
            NamedNode::new("https://ns-a.example/#stock"),
            double_lit(50.0),
        )],
    };
    let bundle = MechanismBundle {
        flow_templates: vec![FlowTemplate {
            id: "flow_a".into(),
            inflow: Some(FlowEndpoint {
                target: "https://ns-a.example/#Item1".into(),
                stock: "https://ns-a.example/#stock".into(),
            }),
            outflow: None,
            rate_expression: "10.0".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    // b:stock 无任何产生动作/流，即便 ns-a#stock 已有 50 且有流入，也必须精准报告 b#stock 不可达！
    let b_unreach = check_static_unreachability(&view, &bundle, "b:Item1.b:stock >= 10");
    assert!(
        b_unreach.is_some(),
        "cross-namespace local_name collision masked unreachability"
    );
}

#[test]
fn mus_neg_01_slack_and_independent_deadlock_not_merged() {
    let wh = "https://example.org/sc#WhEast";
    let stock = "https://example.org/sc#inventoryStock";
    let quads = vec![Quad::triple(
        Term::NamedNode(NamedNode::new(wh)),
        NamedNode::new(stock),
        double_lit(30.0),
    )];
    let prefixes = PrefixMap::default();
    let goal = eval_goal_on_quads(&prefixes, &quads, &format!("{wh}.{stock} >= 100")).unwrap();
    let cands = vec![
        (
            res_atom(
                wh,
                "https://example.org/sc#singleSupplierCap",
                BoundPolarity::UpperBound,
                40_000_000,
            ),
            RigidityTier::RelaxableTransitionMechanism,
        ),
        (
            res_atom(
                wh,
                "https://example.org/sc#warehouseMaxCap",
                BoundPolarity::UpperBound,
                1_000_000_000_000,
            ),
            RigidityTier::RelaxableTransitionMechanism,
        ),
        (
            res_atom(wh, stock, BoundPolarity::UpperBound, 50_000_000),
            RigidityTier::RelaxableTransitionMechanism,
        ),
    ];
    let mut oracle =
        SemanticConstraintOracle::build(&goal, &prefixes, &quads, None, &cands, Some(10));
    let out = extract_deterministic_mus(&cands, true, &BottleneckCutBudget::default(), &mut oracle);
    assert!(out.is_verified_one_minimal);
    assert_eq!(
        out.atoms.len(),
        1,
        "independent deadlocks & slack maxCap must reduce to size-1 1-minimal MUS: {:?}",
        out.atoms
    );
    assert!(
        !format!("{:?}", out.atoms).contains("warehouseMaxCap"),
        "slack bound leaked into MUS"
    );
}

#[test]
fn inv_sound_03_monotone_and_linear_redteam_counterexamples() {
    let wh = "https://example.org/sc#WhEast";
    let stock = "https://example.org/sc#inventoryStock";
    let clear = "https://example.org/sc#clearance";

    // 1. 非空已满足前置条件仍写入 forbidden -> 必拒签 MonotonePredicateTrap
    let m_cert = InvariantCertificateSpec::MonotonePredicateTrap {
        certificate_id: "m1".into(),
        forbidden_predicates: BTreeSet::from([(Some(wh.into()), clear.into())]),
        locked_predicates: BTreeSet::new(),
    };
    let mut m_ctx = InvariantCheckContext::default();
    m_ctx
        .goal_required_positives
        .insert((Some(wh.into()), clear.into()));
    m_ctx.action_schemas.push(ActionSchema {
        id: "approve".into(),
        preconditions: vec![format!("{wh}.{stock} >= 10")],
        effects: vec![GraphEffect::SetProperty {
            target: wh.into(),
            predicate: clear.into(),
            value: "true".into(),
        }],
        ..Default::default()
    });
    assert!(!verify_inductive_invariant(&m_cert, &m_ctx).verified);

    // 2. SRL 规则头派生 forbidden -> 必拒签
    let mut srl_ctx = InvariantCheckContext::default();
    srl_ctx
        .goal_required_positives
        .insert((Some(wh.into()), clear.into()));
    srl_ctx.srl_head_predicates.insert(clear.into());
    assert!(!verify_inductive_invariant(&m_cert, &srl_ctx).verified);

    // 3. 正数微增截断 (w_A=1_000_000, d_A=-0.5; w_B=1_000_001, d_B=+0.5) -> 净增 +0.5 micros 必拒签
    let wb = "https://example.org/sc#WhB";
    let l_cert = InvariantCertificateSpec::LinearConservationUpperTrap {
        certificate_id: "l_round".into(),
        weighted_stocks: vec![
            WeightedStockTermDto {
                entity_iri: wh.into(),
                property_iri: stock.into(),
                weight_micros: 1_000_000,
            },
            WeightedStockTermDto {
                entity_iri: wb.into(),
                property_iri: stock.into(),
                weight_micros: 1_000_001,
            },
        ],
        upper_bound_micros: 50_000_000,
    };
    let mut l_ctx = InvariantCheckContext::default();
    l_ctx
        .initial_stocks_micros
        .insert((wh.into(), stock.into()), 20_000_000);
    l_ctx
        .initial_stocks_micros
        .insert((wb.into(), stock.into()), 20_000_000);
    l_ctx
        .goal_lower_bounds_micros
        .insert((wh.into(), stock.into()), 60_000_000);
    l_ctx
        .hard_stock_lower_bounds_micros
        .insert((wb.into(), stock.into()), 0);
    l_ctx.action_schemas.push(ActionSchema {
        id: "micro_pump".into(),
        effects: vec![
            GraphEffect::JumpStock {
                target: wh.into(),
                stock: stock.into(),
                delta: Some(-0.5),
                delta_param: None,
                delta_factor: None,
            },
            GraphEffect::JumpStock {
                target: wb.into(),
                stock: stock.into(),
                delta: Some(0.5),
                delta_param: None,
                delta_factor: None,
            },
        ],
        ..Default::default()
    });
    assert!(!verify_inductive_invariant(&l_cert, &l_ctx).verified);

    // 4. 初态 10.0 已在 1e-9 容差内满足 >= 10.0000000004 -> 目标下界安全向下取整，必拒签
    let tol_quads = vec![Quad::triple(
        Term::NamedNode(NamedNode::new(wh)),
        NamedNode::new(stock),
        double_lit(10.0),
    )];
    let tol_goal = eval_goal_on_quads(
        &PrefixMap::default(),
        &tol_quads,
        &format!("{wh}.{stock} >= 10.0000000004"),
    )
    .unwrap();
    assert!(tol_goal.satisfied);
    let tol_cert = InvariantCertificateSpec::LinearConservationUpperTrap {
        certificate_id: "l_tol".into(),
        weighted_stocks: vec![WeightedStockTermDto {
            entity_iri: wh.into(),
            property_iri: stock.into(),
            weight_micros: 1_000_000,
        }],
        upper_bound_micros: 10_000_000,
    };
    let tol_ctx = InvariantCheckContext {
        initial_stocks_micros: BTreeMap::from([((wh.into(), stock.into()), 10_000_000)]),
        goal_lower_bounds_micros: tol_goal.lower_bounds_micros,
        ..Default::default()
    };
    assert!(!verify_inductive_invariant(&tol_cert, &tol_ctx).verified);

    // 5. 缺少非目标加权存量硬下界 -> 必拒签
    let mut no_lb_ctx = l_ctx.clone();
    no_lb_ctx.action_schemas.clear();
    no_lb_ctx.hard_stock_lower_bounds_micros.clear();
    assert!(!verify_inductive_invariant(&l_cert, &no_lb_ctx).verified);

    // 6. 参数化 target "?wh" 正向 JumpStock 与 i64::MAX 溢出权重 -> 必拒签
    let mut param_ctx = l_ctx.clone();
    param_ctx.action_schemas = vec![ActionSchema {
        id: "param_boost".into(),
        effects: vec![GraphEffect::JumpStock {
            target: "?wh".into(),
            stock: stock.into(),
            delta: Some(50.0),
            delta_param: None,
            delta_factor: None,
        }],
        ..Default::default()
    }];
    assert!(!verify_inductive_invariant(&l_cert, &param_ctx).verified);
    let ov_cert = InvariantCertificateSpec::LinearConservationUpperTrap {
        certificate_id: "l_ov".into(),
        weighted_stocks: vec![WeightedStockTermDto {
            entity_iri: wh.into(),
            property_iri: stock.into(),
            weight_micros: i64::MAX,
        }],
        upper_bound_micros: 1,
    };
    let ov_ctx = InvariantCheckContext {
        initial_stocks_micros: BTreeMap::from([((wh.into(), stock.into()), 1)]),
        goal_lower_bounds_micros: BTreeMap::from([((wh.into(), stock.into()), 1_000_000_000)]),
        ..Default::default()
    };
    assert!(!verify_inductive_invariant(&ov_cert, &ov_ctx).verified);

    // 7. FiniteQuotientClosureTrap 缺失转移键 / abstract_transitions_complete=false -> 必拒签
    let q_cert = InvariantCertificateSpec::FiniteQuotientClosureTrap {
        certificate_id: "fq_miss".into(),
        projected_properties: vec![(wh.into(), "status".into())],
        closed_abstract_states: BTreeSet::from([vec!["closed".into()]]),
    };
    let q_ctx = InvariantCheckContext {
        initial_abstract_state: Some(vec!["closed".into()]),
        goal_abstract_states: BTreeSet::from([vec!["open".into()]]),
        abstract_transitions_complete: false,
        ..Default::default()
    };
    assert!(!verify_inductive_invariant(&q_cert, &q_ctx).verified);
}

#[test]
fn hg_dom_04_multihop_cross_entity_reverse_and_alloc_guard() {
    let wh_east = "https://example.org/sc#WhEast";
    let wh_south = "https://example.org/sc#WhSouth";
    let stock = "https://example.org/sc#inventoryStock";
    let view = SimpleView {
        world_id: "w".into(),
        branch_id: "main".into(),
        head: "v2:0".into(),
        prefixes: PrefixMap::default(),
        quads: vec![Quad::triple(
            Term::NamedNode(NamedNode::new(wh_east)),
            NamedNode::new(stock),
            double_lit(30.0),
        )],
    };
    let bundle = MechanismBundle {
        action_schemas: vec![
            ActionSchema {
                id: "urn:act:restock_east".into(),
                preconditions: vec![format!(
                    "{wh_east}.https://example.org/sc#permit == approved"
                )],
                effects: vec![GraphEffect::JumpStock {
                    target: wh_east.into(),
                    stock: stock.into(),
                    delta: Some(80.0),
                    delta_param: None,
                    delta_factor: None,
                }],
                ..Default::default()
            },
            ActionSchema {
                id: "urn:act:grant_permit".into(),
                preconditions: vec!["audit_gate == cleared".into()],
                effects: vec![GraphEffect::SetProperty {
                    target: wh_east.into(),
                    predicate: "https://example.org/sc#permit".into(),
                    value: "approved".into(),
                }],
                ..Default::default()
            },
            // 无守卫反向扣减动作（严禁把 dominator_atoms 清零！）
            ActionSchema {
                id: "urn:act:consume_east".into(),
                effects: vec![GraphEffect::JumpStock {
                    target: wh_east.into(),
                    stock: stock.into(),
                    delta: Some(-5.0),
                    delta_param: None,
                    delta_factor: None,
                }],
                ..Default::default()
            },
        ],
        // 华南仓无守卫流入（严禁串扰华东仓！）
        flow_templates: vec![FlowTemplate {
            id: "urn:flow:south".into(),
            inflow: Some(FlowEndpoint {
                target: wh_south.into(),
                stock: stock.into(),
            }),
            rate_expression: "10.0".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (hg, root) =
        build_world_hypergraph(&view, &bundle, &format!("{wh_east}.{stock} >= 100")).unwrap();
    match compute_dominator_cut(&hg, root, &BottleneckCutBudget::default()) {
        DominatorCutOutcome::Converged {
            dominator_atoms, ..
        } => {
            assert!(
                dominator_atoms
                    .iter()
                    .any(|a| a.canonical_id().contains("grant_permit#guard:0")),
                "expected multi-hop upstream guard grant_permit#guard:0, got {dominator_atoms:?}"
            );
        }
        other => panic!("expected converged, got {other:?}"),
    }

    // n_atoms = 0, n_or = 1024, max_alloc_bytes = 512 必须在堆分配前触发 MaxAllocBytes！
    let mut empty_hg = AndOrHypergraph::default();
    for i in 0..1024 {
        empty_hg.add_or_node(OrNode {
            label: format!("n{i}"),
            initially_satisfied: false,
            leaf_atom: None,
            incoming_edges: Vec::new(),
        });
    }
    let tight = BottleneckCutBudget {
        max_alloc_bytes: 512,
        ..Default::default()
    };
    assert!(matches!(
        compute_dominator_cut(&empty_hg, 0, &tight),
        DominatorCutOutcome::Truncated(t) if t.trigger == CutBudgetTrigger::MaxAllocBytes
    ));
}

#[test]
fn qx_bound_05_empty_sat_immutable_bg_and_elapsed_timeout() {
    // 1. n == 0 且背景 SAT -> AllSatisfiable（严禁盲判 BackgroundCoreUnsat）
    let mut sat_oracle = ClosureOracle {
        calls: 0,
        predicate: Box::new(|_| Some("sat_bg".into())),
    };
    let empty_out =
        extract_deterministic_mus(&[], false, &BottleneckCutBudget::default(), &mut sat_oracle);
    assert_eq!(empty_out.verdict, MusSearchVerdict::AllSatisfiable);

    // 2. ImmutableBackground 永不被删除也不混入 atoms 输出
    let cands = vec![
        (
            action_guard("urn:ex:phys", 0, "conservation"),
            RigidityTier::ImmutableBackground,
        ),
        (
            action_guard("urn:ex:soft", 0, "cap"),
            RigidityTier::RelaxableTransitionMechanism,
        ),
    ];
    let mut bg_oracle = ClosureOracle {
        calls: 0,
        predicate: Box::new(|active| {
            if active.contains(&0) && active.contains(&1) {
                None
            } else {
                Some("ok".into())
            }
        }),
    };
    let bg_out = extract_deterministic_mus(
        &cands,
        false,
        &BottleneckCutBudget::default(),
        &mut bg_oracle,
    );
    assert_eq!(bg_out.atoms.len(), 1);
    assert_eq!(bg_out.atoms[0].atom, action_guard("urn:ex:soft", 0, "cap"));

    // 3. max_elapsed_ms 超时熔断保留非空上界核
    let mut slow_oracle = ClosureOracle {
        calls: 0,
        predicate: Box::new(|active| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            if active.is_empty() {
                Some("bg_ok".into())
            } else {
                None
            }
        }),
    };
    let short_budget = BottleneckCutBudget {
        max_elapsed_ms: 2,
        ..Default::default()
    };
    let to_out = extract_deterministic_mus(&cands, false, &short_budget, &mut slow_oracle);
    assert!(
        matches!(to_out.verdict, MusSearchVerdict::TruncatedBudget(t) if t.trigger == CutBudgetTrigger::MaxElapsedMs)
    );
    assert!(
        !to_out.atoms.is_empty(),
        "timeout truncation must preserve non-empty upper core"
    );
}
