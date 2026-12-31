//! Issue `#146`：SPARQL 统一代价优化器（CBO）与物理算子选择集成回归。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, Expr, GraphName, GraphPattern, TriplePattern, Variable};
use rena_sparql::ast::{PredicatePat, TermPat};
use rena_sparql::exec::analyze::PlanTreeMeta;
use rena_sparql::exec::join::JoinAlgorithm;
use rena_sparql::exec::physical::{self, PhysicalOp};
use rena_sparql::exec::{execute_query_with_config, explain_plan, ExecConfig, QueryResult};
use rena_sparql::optimize::cbo::physical_select::{finalize_physical_plan, MAX_SAFE_RIGHT_DEPTH};
use rena_sparql::optimize::{HeuristicEstimator, MemStatsProvider, Optimizer, StatisticsProvider};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, WriteTx};
use std::collections::BTreeMap;
use std::sync::Arc;

const EX: &str = "http://ex.dev/";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn(XSD_INT)),
        lang: None,
        dir: None,
    })
}

fn collect_stats<D: Dataset>(ds: &D) -> Arc<dyn StatisticsProvider + Send + Sync> {
    Arc::new(MemStatsProvider::collect(&ds.default_graph().expect("g")))
}

fn explain_str<D: Dataset>(ds: &D, sparql: &str, cfg: &ExecConfig) -> String {
    let alg = algebra::translate(&parse_query(sparql).expect("p")).expect("a");
    explain_plan(ds, &alg, cfg).expect("explain")
}

fn run_select<D: Dataset>(ds: &D, sparql: &str, cfg: &ExecConfig) -> Vec<BTreeMap<String, String>> {
    let alg = algebra::translate(&parse_query(sparql).expect("p")).expect("a");
    let QueryResult::Select(rows) = execute_query_with_config(ds, &alg, cfg).expect("exec") else {
        panic!("expected SELECT result");
    };
    let mut out: Vec<BTreeMap<String, String>> = rows
        .into_iter()
        .map(|r| r.into_iter().map(|(k, v)| (k, format!("{v:?}"))).collect())
        .collect();
    out.sort();
    out
}

#[test]
fn t01_mcv_skew_join_ordering_memory_and_disk() {
    let ds_mem = MemoryDataset::new(1);
    let dir = tempfile::tempdir().expect("tempdir");
    let ds_disk = DiskDataset::open(dir.path(), 146).expect("open disk");
    {
        let (mut mtx, mut dtx) = (
            ds_mem.begin_write().unwrap(),
            ds_disk.begin_write().unwrap(),
        );
        for i in 0..400 {
            let s = Term::NamedNode(nn(&format!("{EX}n/{i}")));
            let val = if i < 2 { "rare_vip" } else { "standard" };
            for q in [
                Quad::triple(s.clone(), nn(&format!("{EX}attr")), lit("popular_val")),
                Quad::triple(s, nn(&format!("{EX}kind")), lit(val)),
            ] {
                mtx.insert(&q).unwrap();
                dtx.insert(&q).unwrap();
            }
        }
        mtx.commit().unwrap();
        dtx.commit().unwrap();
    }

    let sparql =
        format!("SELECT ?x WHERE {{ ?x <{EX}attr> \"popular_val\" . ?x <{EX}kind> \"rare_vip\" }}");
    let cfg_mem = ExecConfig {
        stats: Some(collect_stats(&ds_mem)),
        ..Default::default()
    };
    let cfg_disk = ExecConfig {
        stats: Some(collect_stats(&ds_disk)),
        ..Default::default()
    };

    for (name, plan) in [
        ("mem", explain_str(&ds_mem, &sparql, &cfg_mem)),
        ("disk", explain_str(&ds_disk, &sparql, &cfg_disk)),
    ] {
        let p_rare = plan.find("rare_vip").expect("rare scan");
        let p_pop = plan.find("popular_val").expect("popular scan");
        assert!(
            p_rare < p_pop,
            "{name} must scan MCV rare constant first: {plan}"
        );
    }

    let r_mem = run_select(&ds_mem, &sparql, &cfg_mem);
    let r_disk = run_select(&ds_disk, &sparql, &cfg_disk);
    assert_eq!(r_mem.len(), 2);
    assert_eq!(r_mem, r_disk);
    assert_eq!(r_mem, run_select(&ds_mem, &sparql, &ExecConfig::default()));
}

#[test]
fn t02_inline_range_histogram_drives_join_order_and_parity() {
    let ds_mem = MemoryDataset::new(1);
    let dir = tempfile::tempdir().expect("tempdir");
    let ds_disk = DiskDataset::open(dir.path(), 146).expect("open disk");
    {
        let (mut mtx, mut dtx) = (
            ds_mem.begin_write().unwrap(),
            ds_disk.begin_write().unwrap(),
        );
        for i in 1..=600i64 {
            let s = Term::NamedNode(nn(&format!("{EX}s/{i}")));
            let qs = Quad::triple(s.clone(), nn(&format!("{EX}score")), int_lit(i));
            mtx.insert(&qs).unwrap();
            dtx.insert(&qs).unwrap();
            if i <= 200 {
                let qg = Quad::triple(s, nn(&format!("{EX}group")), lit("G"));
                mtx.insert(&qg).unwrap();
                dtx.insert(&qg).unwrap();
            }
        }
        mtx.commit().unwrap();
        dtx.commit().unwrap();
    }

    let cfg_mem = ExecConfig {
        stats: Some(collect_stats(&ds_mem)),
        ..Default::default()
    };
    let cfg_disk = ExecConfig {
        stats: Some(collect_stats(&ds_disk)),
        ..Default::default()
    };

    let narrow = format!(
        "SELECT ?x ?s WHERE {{ ?x <{EX}group> \"G\" . ?x <{EX}score> ?s . FILTER(?s >= 195 && ?s <= 200) }}"
    );
    let wide = format!(
        "SELECT ?x ?s WHERE {{ ?x <{EX}score> ?s . ?x <{EX}group> \"G\" . FILTER(?s >= 1 && ?s <= 590) }}"
    );

    for (name, pn, pw) in [
        (
            "mem",
            explain_str(&ds_mem, &narrow, &cfg_mem),
            explain_str(&ds_mem, &wide, &cfg_mem),
        ),
        (
            "disk",
            explain_str(&ds_disk, &narrow, &cfg_disk),
            explain_str(&ds_disk, &wide, &cfg_disk),
        ),
    ] {
        assert!(
            pn.contains("\"op\":\"IndexRangeScan\""),
            "{name} narrow: {pn}"
        );
        assert!(
            pn.find("IndexRangeScan").unwrap() < pn.find("\"G\"").unwrap(),
            "{name} narrow order: {pn}"
        );
        assert!(
            pw.find("\"G\"").unwrap() < pw.find("http://ex.dev/score").unwrap(),
            "{name} wide order: {pw}"
        );
    }

    assert_eq!(run_select(&ds_disk, &narrow, &cfg_disk).len(), 6);
    assert_eq!(
        run_select(&ds_disk, &wide, &cfg_disk),
        run_select(&ds_mem, &wide, &ExecConfig::default())
    );
}

#[test]
fn t03_dp_bushy_plan_preserved_and_matches_baseline() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..120 {
            let a = Term::NamedNode(nn(&format!("{EX}a/{i}")));
            let b = Term::NamedNode(nn(&format!("{EX}b/{i}")));
            tx.insert(&Quad::triple(a.clone(), nn(&format!("{EX}p1")), lit("x")))
                .unwrap();
            tx.insert(&Quad::triple(
                a.clone(),
                nn(&format!("{EX}p2")),
                lit(if i < 2 { "only_a" } else { "rest_a" }),
            ))
            .unwrap();
            tx.insert(&Quad::triple(b.clone(), nn(&format!("{EX}q1")), lit("y")))
                .unwrap();
            tx.insert(&Quad::triple(
                b.clone(),
                nn(&format!("{EX}q2")),
                lit(if i < 3 { "only_b" } else { "rest_b" }),
            ))
            .unwrap();
            tx.insert(&Quad::triple(a, nn(&format!("{EX}link")), b))
                .unwrap();
        }
        tx.commit().unwrap();
    }

    let sparql = format!(
        "SELECT ?a ?b WHERE {{ ?a <{EX}p1> \"x\" . ?a <{EX}p2> \"only_a\" . ?a <{EX}link> ?b . ?b <{EX}q1> \"y\" . ?b <{EX}q2> \"only_b\" }}"
    );
    let cfg = ExecConfig {
        stats: Some(collect_stats(&ds)),
        ..Default::default()
    };
    let r_opt = run_select(&ds, &sparql, &cfg);
    assert_eq!(r_opt.len(), 2);
    assert_eq!(r_opt, run_select(&ds, &sparql, &ExecConfig::default()));

    let p_scan = |s: &str, p: &str, o: &str| TriplePattern {
        s: TermPat::Var(s.to_string()),
        p: PredicatePat::Iri(format!("{EX}{p}")),
        o: TermPat::Var(o.to_string()),
    };
    let bushy_alg = GraphPattern::Join(
        Box::new(GraphPattern::Bgp(vec![
            p_scan("a", "p1", "v1"),
            p_scan("a", "p2", "v2"),
        ])),
        Box::new(GraphPattern::Bgp(vec![
            p_scan("a", "link", "b"),
            p_scan("b", "q1", "v3"),
        ])),
    );
    let bushy_phys =
        physical::plan_with_estimator_in(&bushy_alg, None, false, &GraphName::Default).unwrap();
    let PhysicalOp::Join { right, .. } = &bushy_phys else {
        panic!("expected root Join");
    };
    assert!(
        matches!(right.as_ref(), PhysicalOp::Join { .. }),
        "plan_join must preserve Bushy right Join subtree"
    );
}

#[test]
fn t04_wcoj_rejection_emits_join_not_cyclic_bgp_and_parity() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..100 {
            let s = Term::NamedNode(nn(&format!("{EX}e/{i}")));
            let m = Term::NamedNode(nn(&format!("{EX}m/{i}")));
            let t = Term::NamedNode(nn(&format!("{EX}t/{i}")));
            tx.insert(&Quad::triple(s.clone(), nn(&format!("{EX}p1")), m.clone()))
                .unwrap();
            tx.insert(&Quad::triple(m, nn(&format!("{EX}p2")), t.clone()))
                .unwrap();
            tx.insert(&Quad::triple(t, nn(&format!("{EX}p3")), s))
                .unwrap();
        }
        tx.commit().unwrap();
    }

    let sparql =
        format!("SELECT ?a ?b ?c WHERE {{ ?a <{EX}p1> ?b . ?b <{EX}p2> ?c . ?c <{EX}p3> ?a }}");
    let alg = algebra::translate(&parse_query(&sparql).unwrap()).unwrap();
    let stats = collect_stats(&ds);

    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator {
            stats: Some(stats.clone()),
        })),
    };
    let optimized = opt.optimize_in_with_opts(alg.pattern.clone(), &GraphName::Default, true);
    let core = match &optimized {
        GraphPattern::Project { inner, .. } => inner.as_ref(),
        other => other,
    };
    assert!(
        matches!(core, GraphPattern::Join(_, _)),
        "when DP rejects WCOJ, output must be GraphPattern::Join: {optimized:?}"
    );

    let cfg_w = ExecConfig {
        stats: Some(stats.clone()),
        disable_wcoj: false,
        ..Default::default()
    };
    let cfg_b = ExecConfig {
        stats: Some(stats),
        disable_wcoj: true,
        ..Default::default()
    };
    let plan = explain_str(&ds, &sparql, &cfg_w);
    assert!(
        !plan.contains("\"op\":\"Leapfrog\""),
        "unexpected Leapfrog: {plan}"
    );
    let res_w = run_select(&ds, &sparql, &cfg_w);
    assert_eq!(res_w.len(), 100);
    assert_eq!(res_w, run_select(&ds, &sparql, &cfg_b));
}

#[test]
fn t05_t06_hash_vs_inl_right_depth_cap_and_10k_chain() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..60 {
            let s = Term::NamedNode(nn(&format!("{EX}h/{i}")));
            tx.insert(&Quad::triple(s.clone(), nn(&format!("{EX}p")), int_lit(i)))
                .unwrap();
            tx.insert(&Quad::triple(s, nn(&format!("{EX}q")), lit("ok")))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let stats = collect_stats(&ds);
    let est = HeuristicEstimator {
        stats: Some(stats.clone()),
    };
    let sub_q = format!(
        "SELECT ?s ?c WHERE {{ ?s <{EX}q> \"ok\" . {{ SELECT ?s (COUNT(?v) AS ?c) WHERE {{ ?s <{EX}p> ?v }} GROUP BY ?s }} }}"
    );
    let cfg = ExecConfig {
        stats: Some(stats),
        ..Default::default()
    };
    let plan = explain_str(&ds, &sub_q, &cfg);
    assert!(
        plan.contains("HashBuildLeftProbeRight"),
        "expected HashBuildLeftProbeRight: {plan}"
    );
    assert_eq!(run_select(&ds, &sub_q, &cfg).len(), 60);

    let make_scan = |v: &str| PhysicalOp::IndexScan {
        pattern: TriplePattern {
            s: TermPat::Var("x".to_string()),
            p: PredicatePat::Iri(format!("{EX}p")),
            o: TermPat::Var(v.to_string()),
        },
        graph: GraphName::Default,
    };
    let mut chain40 = make_scan("v0");
    for i in 1..40 {
        chain40 = PhysicalOp::Join {
            left: Box::new(chain40),
            right: Box::new(make_scan(&format!("v{i}"))),
            algorithm: JoinAlgorithm::IndexNestedLoop { keys: vec![] },
        };
    }
    let (fin40, _) = finalize_physical_plan(chain40, Some(&est), &GraphName::Default, true);
    let mut cur = &fin40;
    while let PhysicalOp::Join { left, right, .. } = cur {
        enum F<'a> {
            D(&'a PhysicalOp),
            S,
        }
        let (mut st, mut h) = (vec![F::D(right)], Vec::new());
        while let Some(f) = st.pop() {
            match f {
                F::D(PhysicalOp::Join {
                    left: l, right: r, ..
                }) => {
                    st.push(F::S);
                    st.push(F::D(r));
                    st.push(F::D(l));
                }
                F::D(_) => h.push(0usize),
                F::S => {
                    let rv = h.pop().unwrap();
                    let lv = h.pop().unwrap();
                    h.push(lv.max(rv) + 1);
                }
            }
        }
        assert!(h.pop().unwrap() <= MAX_SAFE_RIGHT_DEPTH);
        cur = left;
    }

    let mut chain10k = make_scan("k0");
    for i in 1..=10_000 {
        chain10k = PhysicalOp::Join {
            left: Box::new(chain10k),
            right: Box::new(make_scan(&format!("k{i}"))),
            algorithm: JoinAlgorithm::IndexNestedLoop { keys: vec![] },
        };
    }
    let (fin10k, cost10k) = finalize_physical_plan(chain10k, None, &GraphName::Default, true);
    let meta10k = PlanTreeMeta::build(&fin10k);
    assert_eq!(meta10k.node_count(), 20_001);
    assert_eq!(cost10k.costs.len(), 20_001);
    assert!(physical::op_to_json(&fin10k).starts_with("{\"op\":\"Join\""));
}

#[test]
fn t06_local_filter_scope_mcv_inline_priority_and_over64_filters() {
    // 1. 非根包裹层局部 Filter 作用域保护（不可跨越未绑定 Join 臂上提）
    let ds_scope = MemoryDataset::new(1);
    let iri = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    {
        let mut tx = ds_scope.begin_write().unwrap();
        for (s, p, o) in [
            ("y1", "p", iri("z1")),
            ("a1", "q", int_lit(10)),
            ("a2", "r", int_lit(10)),
        ] {
            tx.insert(&Quad::triple(iri(s), nn(&format!("{EX}{p}")), o))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let cfg_scope = ExecConfig {
        stats: Some(collect_stats(&ds_scope)),
        ..Default::default()
    };
    let q_local =
        format!("SELECT ?y ?x WHERE {{ {{ ?y <{EX}p> ?z . FILTER(?x > 1) }} . ?a <{EX}q> ?x }}");
    assert!(run_select(&ds_scope, &q_local, &cfg_scope).is_empty());
    let q_union_local = format!("SELECT ?y ?a ?x WHERE {{ {{ {{ ?y <{EX}p> ?z }} UNION {{ ?a <{EX}q> ?x }} FILTER(?x > 1) }} . ?a2 <{EX}r> ?x }}");
    let u_rows = run_select(&ds_scope, &q_union_local, &cfg_scope);
    assert_eq!(u_rows.len(), 1);
    assert!(u_rows.iter().all(|r| !r.contains_key("y")));

    // 2. 内联数值热点 `= 42` 优先命中 MCV（不被直方图多值桶误算 0.0）
    let ds_hot = MemoryDataset::new(1);
    {
        let mut tx = ds_hot.begin_write().unwrap();
        for i in 0..200 {
            let s = Term::NamedNode(nn(&format!("{EX}h/{i}")));
            tx.insert(&Quad::triple(
                s.clone(),
                nn(&format!("{EX}kind")),
                int_lit(if i < 180 { 42 } else { i }),
            ))
            .unwrap();
            if i < 10 {
                tx.insert(&Quad::triple(s, nn(&format!("{EX}tag")), lit("vip")))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let cfg_hot = ExecConfig {
        stats: Some(collect_stats(&ds_hot)),
        ..Default::default()
    };
    let q_pt = format!("SELECT ?s WHERE {{ ?s <{EX}kind> ?k . FILTER(?k = 42) }}");
    let v_pt: serde_json::Value =
        serde_json::from_str(&explain_str(&ds_hot, &q_pt, &cfg_hot)).unwrap();
    assert!(v_pt["est_rows"].as_f64().unwrap_or(0.0) >= 100.0);
    let q_hot_join =
        format!("SELECT ?s WHERE {{ ?s <{EX}kind> ?k . ?s <{EX}tag> \"vip\" . FILTER(?k = 42) }}");
    assert_eq!(run_select(&ds_hot, &q_hot_join, &cfg_hot).len(), 10);

    // 3. >64 条合取 FILTER 在 root 单次收口，不按叶子/中间连接重复包裹
    let filters_70 = (0..70)
        .map(|i| format!("?v != {i}"))
        .collect::<Vec<_>>()
        .join(" && ");
    let q_70 =
        format!("SELECT ?s WHERE {{ ?s <{EX}p> ?v . ?s <{EX}q> ?w . FILTER({filters_70}) }}");
    let alg70 = algebra::translate(&parse_query(&q_70).unwrap()).unwrap();
    let opt70 = Optimizer { estimator: None }.optimize(alg70.pattern);
    let mut stack = vec![&opt70];
    let mut filter_nodes = 0usize;
    while let Some(cur) = stack.pop() {
        match cur {
            GraphPattern::Filter { inner, .. } => {
                filter_nodes += 1;
                stack.push(inner);
            }
            GraphPattern::Project { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Graph { inner, .. }
            | GraphPattern::Group { inner, .. }
            | GraphPattern::Subquery { algebra: inner, .. } => stack.push(inner),
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::LeftJoin {
                left: l, right: r, ..
            }
            | GraphPattern::Minus(l, r)
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(r);
                stack.push(l);
            }
            _ => {}
        }
    }
    assert_eq!(
        filter_nodes, 1,
        ">64 conjunctive filters coalesce without redundant wrappers"
    );
}

#[test]
fn t07_stacked_filters_push_past_right_filter_to_index_range_scan() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 1..=200 {
            let s = Term::NamedNode(nn(&format!("{EX}e/{i}")));
            let y = Term::NamedNode(nn(&format!("{EX}e/{}", (i % 200) + 1)));
            for (p, o) in [
                ("tier", int_lit((i % 100) + 1)),
                ("score", int_lit(i)),
                ("rel", y),
            ] {
                tx.insert(&Quad::triple(s.clone(), nn(&format!("{EX}{p}")), o))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let cfg = ExecConfig {
        stats: Some(collect_stats(&ds)),
        ..Default::default()
    };
    let q = format!(
        "SELECT ?s ?t ?sc WHERE {{ ?s <{EX}tier> ?t . FILTER(?t >= 1 && ?t <= 95) ?s <{EX}rel> ?y . ?y <{EX}score> ?sc . FILTER(?sc >= 198 && ?sc <= 200) }}"
    );
    let plan = explain_str(&ds, &q, &cfg);
    assert!(
        plan.contains("\"op\":\"IndexRangeScan\""),
        "missing IndexRangeScan: {plan}"
    );
    assert!(
        plan.contains("IndexNestedLoop"),
        "expected INL on narrow range: {plan}"
    );
    assert_eq!(
        run_select(&ds, &q, &cfg),
        run_select(&ds, &q, &ExecConfig::default())
    );

    // Negative control: never commute outer pure filter past inner EXISTS/static-error filter.
    let scan = |p: &str, o: &str| {
        let pat = TriplePattern {
            s: TermPat::Var("s".into()),
            p: PredicatePat::Iri(format!("{EX}{p}")),
            o: TermPat::Var(o.into()),
        };
        Box::new(PhysicalOp::IndexScan {
            pattern: pat,
            graph: GraphName::Default,
        })
    };
    let alg = JoinAlgorithm::IndexNestedLoop {
        keys: vec![Variable("s".into())],
    };
    let join = PhysicalOp::Join {
        left: scan("score", "sc"),
        right: scan("tier", "t"),
        algorithm: alg,
    };
    let f_exists = PhysicalOp::Filter {
        input: Box::new(join),
        expr: Expr::Exists(Box::new(GraphPattern::Empty)),
        graph: GraphName::Default,
    };
    let f_outer = PhysicalOp::Filter {
        input: Box::new(f_exists),
        expr: Expr::Ge(
            Box::new(Expr::Variable(Variable("sc".into()))),
            Box::new(Expr::Term(int_lit(1))),
        ),
        graph: GraphName::Default,
    };
    let json = physical::op_to_json(&physical::rewrite_push_filters(f_outer));
    assert!(
        json.starts_with(
            "{\"op\":\"Filter\",\"input\":{\"op\":\"Filter\",\"input\":{\"op\":\"Join\""
        ),
        "must not cross EXISTS: {json}"
    );
}
