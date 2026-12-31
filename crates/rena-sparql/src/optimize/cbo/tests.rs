//! Issue `#146`：CBO 核心单元测试（`T-02..T-05`、`T-07`）。

use super::cardinality::{
    estimate_filter_selectivity, estimate_join_cbo, estimate_mcv_same_term,
    estimate_triple_pattern, CboEstimate,
};
use super::cost::{cost_hash_join, cost_inl_join, should_route_wcoj_ring};
use super::optimize_join_clusters;
use super::{CboContext, CostWeights, NodeCost};
use crate::algebra::{Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PredicatePat, TermPat};
use crate::optimize::estimate::{
    BindingContext, HeuristicEstimator, MemStatsProvider, StatisticsProvider,
};
use crate::optimize::ring;
use rena_rdf::inline_term::{
    encode_inline_f64, format_canonical_double, INLINE_DBL_NEG_SUB_ZERO_ID, INLINE_DBL_ZERO_ID,
    XSD_DOUBLE, XSD_INTEGER,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn iri(s: &str) -> NamedNode {
    NamedNode::new(format!("https://ex.dev/{s}"))
}

fn var(s: &str) -> TermPat {
    TermPat::Var(s.to_string())
}

fn tp_vo(s: &str, p: &str, o: TermPat) -> TriplePattern {
    TriplePattern {
        s: var(s),
        p: PredicatePat::Iri(format!("https://ex.dev/{p}")),
        o,
    }
}

#[test]
fn t02_zero_card_clamp_and_multikey_decay_no_panic() {
    let ctx = CboContext {
        stats: None,
        est: None,
        graph: &GraphName::Default,
        weights: CostWeights::default(),
        allow_wcoj: false,
        limit_hint: None,
    };
    let mk = |c: f64, d: f64| CboEstimate {
        cardinality: c,
        multiplicities: vec![(Variable("x".into()), d), (Variable("y".into()), d)],
        var_domains: vec![],
        var_predicates: vec![],
        var_pred_roles: vec![],
        consumed_pairs: vec![],
        has_real_stats: true,
        range_vars_used: Default::default(),
    };
    // l == 0.0 -> 必须严格返回 0.0 而不触发 f64::clamp panic
    let z = estimate_join_cbo(
        &mk(0.0, 10.0),
        &mk(500.0, 50.0),
        &[Variable("x".into())],
        &ctx,
    );
    assert_eq!(z.cardinality, 0.0);

    // 极小正乘积 l * r = 0.04 < 0.5 -> upper = 0.5，永不 panic
    let tiny = estimate_join_cbo(
        &mk(0.2, 100.0),
        &mk(0.2, 100.0),
        &[Variable("x".into())],
        &ctx,
    );
    assert!((tiny.cardinality - 0.5).abs() < 1e-9);

    // 非上拉连接收缩：10,000 ⋈ 50 (dv=100) 显著小于 max(l, r)=10,000
    let shrunk = estimate_join_cbo(
        &mk(10_000.0, 100.0),
        &mk(50.0, 50.0),
        &[Variable("x".into()), Variable("y".into())],
        &ctx,
    );
    assert!(
        shrunk.cardinality < 1_000.0,
        "shrunk={}",
        shrunk.cardinality
    );
}

#[test]
fn t02_mcv_lang_case_insensitive_cross_numeric_and_double_histogram() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let p_type = iri("type");
    let p_tag = iri("tag");
    let p_temp = iri("temp");
    for i in 0..80 {
        tx.insert(&Quad::triple(
            Term::NamedNode(iri(&format!("p{i}"))),
            p_type.clone(),
            Term::NamedNode(iri("Common")),
        ))
        .unwrap();
    }
    tx.insert(&Quad::triple(
        Term::NamedNode(iri("a0")),
        p_type.clone(),
        Term::NamedNode(iri("Rare")),
    ))
    .unwrap();
    for i in 0..40 {
        let lang = if i % 2 == 0 { "en" } else { "EN" };
        tx.insert(&Quad::triple(
            Term::NamedNode(iri(&format!("t{i}"))),
            p_tag.clone(),
            Term::Literal(Literal {
                lexical: "hot".into(),
                datatype: None,
                lang: Some(lang.into()),
                dir: None,
            }),
        ))
        .unwrap();
    }
    for v in [-10.0f64, -2.0, 0.0, 2.0, 10.0] {
        tx.insert(&Quad::triple(
            Term::NamedNode(iri(&format!("v{v}"))),
            p_temp.clone(),
            Term::Literal(Literal {
                lexical: format_canonical_double(v).unwrap(),
                datatype: Some(NamedNode::new(XSD_DOUBLE)),
                lang: None,
                dir: None,
            }),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    let g = ds.default_graph().unwrap();
    let stats = MemStatsProvider::collect(&g);
    assert!(stats.estimated_bytes() > 200);

    let mcv_tag = stats.predicate_object_mcv_in(&p_tag, None).unwrap();
    assert_eq!(mcv_tag.len(), 1, "@en 与 @EN 应合并为一条 MCV");
    assert_eq!(mcv_tag[0].count, 40);

    let ctx = CboContext {
        stats: Some(&stats),
        est: None,
        graph: &GraphName::Default,
        weights: CostWeights::default(),
        allow_wcoj: false,
        limit_hint: None,
    };
    let est_common = estimate_triple_pattern(
        &tp_vo("s", "type", TermPat::Iri(iri("Common").0)),
        &BindingContext::default(),
        &ctx,
    );
    let est_rare = estimate_triple_pattern(
        &tp_vo("s", "type", TermPat::Iri(iri("Rare").0)),
        &BindingContext::default(),
        &ctx,
    );
    assert!(est_common.cardinality >= 79.0);
    assert!(est_rare.cardinality <= 2.0, "rare={}", est_rare.cardinality);

    // 范围直方图 + 整数 MCV 等值
    let temp_pat = tp_vo("s", "temp", var("t"));
    let temp_est = estimate_triple_pattern(&temp_pat, &BindingContext::default(), &ctx);
    let f_gt0 = Expr::Gt(
        Box::new(Expr::Variable(Variable("t".into()))),
        Box::new(Expr::Term(Term::Literal(Literal {
            lexical: "0".into(),
            datatype: Some(NamedNode::new(XSD_INTEGER)),
            lang: None,
            dir: None,
        }))),
    );
    let (sel, used) = estimate_filter_selectivity(&f_gt0, &temp_est, &ctx);
    assert!(used.is_some() && sel > 0.1 && sel < 0.75, "sel={sel}");
    assert_eq!(
        estimate_mcv_same_term(
            mcv_tag,
            &Term::Literal(Literal {
                lexical: "hot".into(),
                datatype: None,
                lang: Some("En".into()),
                dir: None
            }),
            40,
            1
        ),
        40.0
    );
    let _ = (
        INLINE_DBL_NEG_SUB_ZERO_ID,
        INLINE_DBL_ZERO_ID,
        encode_inline_f64(0.0),
    );
}

#[test]
fn t03_cost_hash_multistage_and_inl_limit() {
    let w = CostWeights::default();
    let l = NodeCost::new(100.0, 1.0, 1.0, 5.0, 0.0);
    let r = NodeCost::new(100_000.0, 1.0, 200.0, 5_000.0, 0.0);
    let stage_non_last = cost_hash_join(l, r, 100.0, false, false, Some(5), &w);
    let stage_last = cost_hash_join(l, r, 100.0, false, true, Some(5), &w);
    assert!(
        stage_non_last.total_cost > stage_last.total_cost * 2.0,
        "非末级 HashJoinStage 绝不可受 LIMIT 折减"
    );
    let inl_small = cost_inl_join(
        NodeCost::new(3.0, 0.1, 0.2, 0.2, 0.0),
        r,
        3.0,
        true,
        false,
        Some(3),
        &w,
    );
    let inl_unprobeable = cost_inl_join(
        NodeCost::new(500.0, 0.1, 5.0, 25.0, 0.0),
        r,
        500.0,
        false,
        false,
        None,
        &w,
    );
    let hash_small_build = cost_hash_join(
        NodeCost::new(500.0, 0.1, 5.0, 25.0, 0.0),
        r,
        500.0,
        false,
        true,
        None,
        &w,
    );
    assert!(inl_small.total_cost < stage_last.total_cost);
    assert!(hash_small_build.total_cost < inl_unprobeable.total_cost);
}

#[test]
fn t04_t05_t07_deep_chain_no_overflow_and_wcoj_reject_emits_join() {
    // 1. 10,000 层 Join/Filter 深链在迭代集群提取与短路 DP 下零溢栈
    let mut gp = GraphPattern::Bgp(vec![tp_vo("x0", "p", var("x1"))]);
    for i in 1..2000 {
        gp = GraphPattern::Join(
            Box::new(gp),
            Box::new(GraphPattern::Bgp(vec![tp_vo(
                &format!("x{i}"),
                "p",
                var(&format!("x{}", i + 1)),
            )])),
        );
    }
    let out = optimize_join_clusters(&gp, None, &GraphName::Default, false);
    assert!(!matches!(out, GraphPattern::Empty));

    // 2. DP 否决 WCOJ（allow_wcoj = false）时，三角环绝不能落回多原子环 Bgp
    let tri = vec![
        tp_vo("a", "k", var("b")),
        tp_vo("b", "k", var("c")),
        tp_vo("c", "k", var("a")),
    ];
    assert!(ring::detect_ring(&tri).is_some());
    let est = HeuristicEstimator { stats: None };
    let no_wcoj = optimize_join_clusters(
        &GraphPattern::Bgp(tri.clone()),
        Some(&est),
        &GraphName::Default,
        false,
    );
    assert!(
        matches!(no_wcoj, GraphPattern::Join(_, _)),
        "DP 否决 WCOJ 后不得残余多原子环 Bgp: {no_wcoj:?}"
    );
    assert!(!should_route_wcoj_ring(
        &ring::detect_ring(&tri).unwrap(),
        &est,
        None,
        &GraphName::Default,
        false,
        &CostWeights::default()
    ));
}

#[test]
fn limit_propagates_through_union_and_multi_join_spine_for_inl() {
    use super::physical_select::finalize_physical_plan;
    use crate::exec::join::JoinAlgorithm;
    use crate::exec::physical::PhysicalOp;

    struct HighCountStats;
    impl StatisticsProvider for HighCountStats {
        fn predicate_total(&self, _p: &NamedNode) -> Option<u64> {
            Some(40_000)
        }
        fn predicate_distinct_subject(&self, _p: &NamedNode) -> Option<u64> {
            Some(40_000)
        }
        fn predicate_distinct_object(&self, _p: &NamedNode) -> Option<u64> {
            Some(40_000)
        }
        fn pair_count(&self, _p1: &NamedNode, _p2: &NamedNode) -> Option<u64> {
            None
        }
        fn epoch(&self) -> u64 {
            1
        }
    }

    let scan = |s: &str, p: &str, o: &str| PhysicalOp::IndexScan {
        pattern: tp_vo(s, p, var(o)),
        graph: GraphName::Default,
    };
    let join = |l: PhysicalOp, r: PhysicalOp| PhysicalOp::Join {
        left: Box::new(l),
        right: Box::new(r),
        algorithm: JoinAlgorithm::IndexNestedLoop { keys: vec![] },
    };
    let mk_2stage = |pfx: &str| {
        let j1 = join(
            scan("e1", &format!("{pfx}Id"), "s"),
            scan("e1", &format!("{pfx}Next"), "m1"),
        );
        join(j1, scan("m1", &format!("{pfx}Next"), "e2"))
    };
    let has_hash = |root: &PhysicalOp| -> bool {
        let mut st = vec![root];
        while let Some(cur) = st.pop() {
            match cur {
                PhysicalOp::Join {
                    left,
                    right,
                    algorithm,
                } => {
                    if matches!(algorithm, JoinAlgorithm::HashBuildLeftProbeRight { .. }) {
                        return true;
                    }
                    st.push(left);
                    st.push(right);
                }
                PhysicalOp::Union(l, r)
                | PhysicalOp::LeftJoin {
                    left: l, right: r, ..
                } => {
                    st.push(l);
                    st.push(r);
                }
                PhysicalOp::Slice { input, .. } | PhysicalOp::Project { input, .. } => {
                    st.push(input);
                }
                _ => {}
            }
        }
        false
    };

    let est = HeuristicEstimator {
        stats: Some(std::sync::Arc::new(HighCountStats)),
    };
    // (a) N2 shape: Slice(100) -> Project -> 4-stage Join -> zero HashJoin
    let n2_join = join(
        join(mk_2stage("a"), scan("e2", "aId", "o")),
        scan("m1", "aId", "mid"),
    );
    let n2 = PhysicalOp::Slice {
        start: 0,
        length: Some(100),
        input: Box::new(PhysicalOp::Project {
            input: Box::new(n2_join),
            projection: vec![Variable("s".into())],
        }),
    };
    let (n2_fin, _) = finalize_physical_plan(n2, Some(&est), &GraphName::Default, true);
    assert!(!has_hash(&n2_fin), "N2 LIMIT 100 spine must pick INL");

    // (b) T1 shape: Slice(100) -> Project -> Union(2-stage, 2-stage) -> zero HashJoin
    let t1 = PhysicalOp::Slice {
        start: 0,
        length: Some(100),
        input: Box::new(PhysicalOp::Project {
            input: Box::new(PhysicalOp::Union(
                Box::new(mk_2stage("b")),
                Box::new(mk_2stage("c")),
            )),
            projection: vec![Variable("s".into())],
        }),
    };
    let (t1_fin, _) = finalize_physical_plan(t1, Some(&est), &GraphName::Default, true);
    assert!(
        !has_hash(&t1_fin),
        "T1 Union branches under LIMIT 100 must pick INL"
    );

    // (c) Without LIMIT: 40k join prefers HashBuildLeftProbeRight
    let (no_lim_fin, _) =
        finalize_physical_plan(mk_2stage("d"), Some(&est), &GraphName::Default, true);
    assert!(
        has_hash(&no_lim_fin),
        "unbounded 40k join must still use HashJoin"
    );
}
