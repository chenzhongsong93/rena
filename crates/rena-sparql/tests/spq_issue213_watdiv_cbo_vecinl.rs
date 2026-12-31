//! Issue `#213`：CBO 域感知多键基数 / 角色安全 `pair_count` 与 `VecInlStream` 小根多段扇出并行回归。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphName, GraphPattern, TriplePattern, Variable};
use rena_sparql::ast::{PredicatePat, TermPat};
use rena_sparql::exec::guard::{set_query_guard, GlobalQueryMemoryPool, QueryGuard};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{
    execute_query_with_config, explain_plan, Bindings, ExecConfig, QueryResult,
};
use rena_sparql::optimize::cbo::cardinality::{estimate_join_cbo, CboEstimate};
use rena_sparql::optimize::cbo::join_card::{ROLE_OBJ, ROLE_SUBJ};
use rena_sparql::optimize::cbo::{CboContext, CostWeights};
use rena_sparql::optimize::{HeuristicEstimator, Optimizer, StatisticsProvider};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, ObjectMcvEntry, WriteTx};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

const EX: &str = "http://ex.dev/i213/";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s.to_string())
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn(XSD_INT)),
        lang: None,
        dir: None,
    })
}

fn canon_rows(rows: &[Bindings]) -> Vec<BTreeMap<String, String>> {
    let mut out: Vec<BTreeMap<String, String>> = rows
        .iter()
        .map(|b| {
            b.iter()
                .map(|(k, v)| (k.clone(), format!("{v:?}")))
                .collect()
        })
        .collect();
    out.sort();
    out
}

#[derive(Default)]
struct MockStats {
    preds: HashMap<NamedNode, (u64, u64, u64)>,
    pairs: HashMap<(NamedNode, NamedNode), u64>,
    mcvs: HashMap<NamedNode, Vec<ObjectMcvEntry>>,
}

impl MockStats {
    fn pred(&mut self, p: &str, total: u64, ds: u64, do_: u64) {
        self.preds.insert(nn(p), (total, ds, do_));
    }

    fn pair(&mut self, a: &str, b: &str, cnt: u64) {
        self.pairs.insert((nn(a), nn(b)), cnt);
        self.pairs.insert((nn(b), nn(a)), cnt);
    }

    fn mcv(&mut self, p: &str, term: Term, count: u64) {
        self.mcvs.entry(nn(p)).or_default().push(ObjectMcvEntry {
            term,
            count,
            error: 0,
        });
    }
}

impl StatisticsProvider for MockStats {
    fn predicate_total(&self, p: &NamedNode) -> Option<u64> {
        self.preds.get(p).map(|v| v.0)
    }
    fn predicate_distinct_subject(&self, p: &NamedNode) -> Option<u64> {
        self.preds.get(p).map(|v| v.1)
    }
    fn predicate_distinct_object(&self, p: &NamedNode) -> Option<u64> {
        self.preds.get(p).map(|v| v.2)
    }
    fn pair_count(&self, p1: &NamedNode, p2: &NamedNode) -> Option<u64> {
        self.pairs.get(&(p1.clone(), p2.clone())).copied()
    }
    fn epoch(&self) -> u64 {
        1
    }
    fn all_predicates(&self) -> Vec<NamedNode> {
        self.preds.keys().cloned().collect()
    }
    fn predicate_object_mcv_in(
        &self,
        p: &NamedNode,
        _g: Option<&NamedNode>,
    ) -> Option<&[ObjectMcvEntry]> {
        self.mcvs.get(p).map(Vec::as_slice)
    }
}

fn explain(
    ds: &MemoryDataset,
    sparql: &str,
    stats: Arc<dyn StatisticsProvider + Send + Sync>,
) -> String {
    let alg = algebra::translate(&parse_query(sparql).expect("parse")).expect("alg");
    let cfg = ExecConfig {
        stats: Some(Arc::clone(&stats)),
        ..Default::default()
    };
    explain_plan(ds, &alg, &cfg).expect("explain")
}

#[test]
fn t_spq_01_cbo_ordering_role_safe_pair_count_and_dp_parity() {
    let empty_ds = MemoryDataset::new(21301);

    // 1. 直接验证 estimate_join_cbo：S-O 反例与 O-O > 65,536 均跳过 pair_count 且不置 consumed。
    let mut so_stats = MockStats::default();
    so_stats.pred(&format!("{EX}p_left"), 10_000, 10_000, 10_000);
    so_stats.pred(&format!("{EX}p_right"), 10_000, 10_000, 10_000);
    so_stats.pair(&format!("{EX}p_left"), &format!("{EX}p_right"), 1);
    let ctx_so = CboContext {
        stats: Some(&so_stats),
        est: None,
        graph: &GraphName::Default,
        weights: CostWeights::default(),
        allow_wcoj: false,
        limit_hint: None,
    };
    let mk_est = |card: f64, dom: f64, pred: &str, role: u8| CboEstimate {
        cardinality: card,
        multiplicities: vec![(Variable("x".into()), card.min(dom))],
        var_domains: vec![(Variable("x".into()), dom)],
        var_predicates: vec![(Variable("x".into()), nn(&format!("{EX}{pred}")))],
        var_pred_roles: vec![role],
        consumed_pairs: Vec::new(),
        has_real_stats: true,
        range_vars_used: Default::default(),
    };
    let j_so = estimate_join_cbo(
        &mk_est(10_000.0, 10_000.0, "p_left", ROLE_SUBJ),
        &mk_est(10_000.0, 10_000.0, "p_right", ROLE_OBJ),
        &[Variable("x".into())],
        &ctx_so,
    );
    assert!(
        j_so.cardinality > 1_000.0,
        "S-O pair_count=1 must not collapse: {}",
        j_so.cardinality
    );
    assert!(
        j_so.consumed_pairs.is_empty(),
        "S-O skip must not mark consumed"
    );

    let j_oo_big = estimate_join_cbo(
        &mk_est(80_000.0, 80_000.0, "p_left", ROLE_OBJ),
        &mk_est(80_000.0, 80_000.0, "p_right", ROLE_OBJ),
        &[Variable("x".into())],
        &ctx_so,
    );
    assert!(
        j_oo_big.cardinality > 10_000.0,
        "O-O > 65536 must skip pair_count: {}",
        j_oo_big.cardinality
    );
    assert!(
        j_oo_big.consumed_pairs.is_empty(),
        "O-O skip must not mark consumed"
    );

    // 2. 单点查询（dom=1）O-O 连接跳过 pair_count，保持无偏 ~821（L2/L5 形态）并切 HashJoin。
    let mut pt_stats = MockStats::default();
    pt_stats.pred(&format!("{EX}parent"), 500, 500, 25);
    pt_stats.pred(&format!("{EX}nat"), 20_528, 20_528, 25);
    pt_stats.pred(&format!("{EX}attr"), 4_660, 4_660, 4_660);
    pt_stats.pair(&format!("{EX}parent"), &format!("{EX}nat"), 25);
    let q_pt = format!(
        "SELECT ?v0 ?v1 ?v3 WHERE {{ <{EX}City0> <{EX}parent> ?v3 . ?v0 <{EX}nat> ?v3 . ?v0 <{EX}attr> ?v1 . }}"
    );
    let pt_plan = explain(&empty_ds, &q_pt, Arc::new(pt_stats));
    assert!(
        pt_plan.contains("HashBuildLeftProbeRight"),
        "point lookup fanout (~821 rows) should flip outer join to HashJoin: {pt_plan}"
    );
    let pt_json: serde_json::Value = serde_json::from_str(&pt_plan).unwrap();
    let j1_est = pt_json["input"]["left"]["est_rows"].as_f64().unwrap_or(0.0);
    assert!(
        (j1_est - 821.12).abs() < 1.0,
        "point lookup O-O j1 est_rows={j1_est} expected ~821.12"
    );

    // 3. 链式 1:N 扇出与选择率排序（C2 形态：region 在 includes 之前，job 在 home 之前）。
    let mut c2_stats = MockStats::default();
    c2_stats.pred(&format!("{EX}legal"), 126, 126, 126);
    c2_stats.pred(&format!("{EX}offers"), 92_902, 950, 92_902);
    c2_stats.pred(&format!("{EX}includes"), 87_613, 87_613, 25_000);
    c2_stats.pred(&format!("{EX}region"), 230_000, 92_902, 25);
    c2_stats.mcv(&format!("{EX}region"), iri(&format!("{EX}R5")), 9_194);
    c2_stats.pred(&format!("{EX}purch_for"), 144_538, 144_538, 25_000);
    c2_stats.pred(&format!("{EX}makes_purch"), 146_343, 45_000, 144_538);
    c2_stats.pred(&format!("{EX}home"), 13_014, 13_014, 13_014);
    c2_stats.pred(&format!("{EX}job"), 4_660, 4_660, 4_660);
    c2_stats.pair(&format!("{EX}legal"), &format!("{EX}offers"), 119);
    c2_stats.pair(&format!("{EX}offers"), &format!("{EX}includes"), 87_613);
    c2_stats.pair(&format!("{EX}home"), &format!("{EX}job"), 500);
    let q_c2 = format!(
        "SELECT ?v0 ?v2 ?v3 ?v4 ?v5 ?v6 ?v7 WHERE {{ \
            ?v0 <{EX}legal> ?v1 . \
            ?v0 <{EX}offers> ?v2 . \
            ?v2 <{EX}includes> ?v3 . \
            ?v2 <{EX}region> <{EX}R5> . \
            ?v7 <{EX}purch_for> ?v3 . \
            ?v4 <{EX}makes_purch> ?v7 . \
            ?v4 <{EX}home> ?v6 . \
            ?v4 <{EX}job> ?v5 . \
        }}"
    );
    let c2_plan = explain(&empty_ds, &q_c2, Arc::new(c2_stats));
    assert!(
        c2_plan.find("region").unwrap() < c2_plan.find("includes").unwrap(),
        "C2 shape must probe region before includes: {c2_plan}"
    );
    assert!(
        c2_plan.find("job").unwrap() < c2_plan.find("home").unwrap(),
        "C2 shape must probe job before home: {c2_plan}"
    );

    // 4. 星型连接排序（S2 形态：低基数 tag_role 在高基数 loc 之前）。
    let mut s2_stats = MockStats::default();
    s2_stats.pred(&format!("{EX}nat"), 20_528, 20_528, 25);
    s2_stats.mcv(&format!("{EX}nat"), iri(&format!("{EX}C0")), 5_289);
    s2_stats.pred(&format!("{EX}loc"), 41_434, 41_434, 240);
    s2_stats.pred(&format!("{EX}kind"), 138_786, 138_786, 7);
    s2_stats.mcv(&format!("{EX}kind"), iri(&format!("{EX}Role2")), 20_738);
    s2_stats.pred(&format!("{EX}gender"), 58_814, 58_814, 2);
    let q_s2 = format!(
        "SELECT ?v0 ?v1 ?v3 WHERE {{ \
            ?v0 <{EX}nat> <{EX}C0> . \
            ?v0 <{EX}loc> ?v1 . \
            ?v0 <{EX}kind> <{EX}Role2> . \
            ?v0 <{EX}gender> ?v3 . \
        }}"
    );
    let s2_plan = explain(&empty_ds, &q_s2, Arc::new(s2_stats));
    assert!(
        s2_plan.find("Role2").unwrap() < s2_plan.find("loc").unwrap(),
        "S2 shape must join Role2 before loc: {s2_plan}"
    );

    // 5. DpArena 与 estimate_join_cbo 对含 S-O 误导共现的 4 表连接顺序一致。
    let mut dp_stats = MockStats::default();
    dp_stats.pred(&format!("{EX}seed"), 100, 100, 100);
    dp_stats.pred(&format!("{EX}fan"), 10_000, 100, 10_000);
    dp_stats.pred(&format!("{EX}mid"), 8_000, 8_000, 8_000);
    dp_stats.pred(&format!("{EX}narrow"), 500, 500, 500);
    dp_stats.pair(&format!("{EX}seed"), &format!("{EX}fan"), 100);
    dp_stats.pair(&format!("{EX}fan"), &format!("{EX}mid"), 1); // S-O 欺骗性共现
    let dp_arc: Arc<dyn StatisticsProvider + Send + Sync> = Arc::new(dp_stats);
    let pat = |s: &str, p: &str, o: &str| TriplePattern {
        s: TermPat::Var(s.to_string()),
        p: PredicatePat::Iri(format!("{EX}{p}")),
        o: TermPat::Var(o.to_string()),
    };
    let bgp = GraphPattern::Bgp(vec![
        pat("a", "seed", "v1"),
        pat("a", "fan", "b"),
        pat("c", "mid", "b"),
        pat("b", "narrow", "v2"),
    ]);
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator {
            stats: Some(dp_arc.clone()),
        })),
    };
    let ordered = format!(
        "{:?}",
        opt.optimize_in_with_opts(bgp, &GraphName::Default, false)
    );
    assert!(
        ordered.find("narrow").unwrap() < ordered.find("mid").unwrap(),
        "DpArena must reject deceptive S-O pair_count and put narrow before mid: {ordered}"
    );

    // 6. DpArena 覆盖 O-O 欺骗性共现跳过、自环 ROLE_BOTH 与 var_domains 不被 joined_card 钳位。
    let mut oo_dp = MockStats::default();
    oo_dp.pred(&format!("{EX}o_left"), 10_000, 10_000, 10_000);
    oo_dp.pred(&format!("{EX}o_right"), 10_000, 10_000, 10_000);
    oo_dp.pred(&format!("{EX}o_narrow"), 200, 200, 200);
    oo_dp.pair(&format!("{EX}o_left"), &format!("{EX}o_right"), 1);
    let oo_bgp = GraphPattern::Bgp(vec![
        pat("a", "o_left", "k"),
        pat("b", "o_right", "k"),
        pat("c", "o_narrow", "k"),
    ]);
    let oo_opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator {
            stats: Some(Arc::new(oo_dp)),
        })),
    };
    let oo_ord = format!(
        "{:?}",
        oo_opt.optimize_in_with_opts(oo_bgp, &GraphName::Default, false)
    );
    assert!(
        oo_ord.find("o_narrow").unwrap() < oo_ord.find("o_right").unwrap(),
        "DpArena must skip deceptive O-O pair_count: {oo_ord}"
    );

    let mut sl_stats = MockStats::default();
    sl_stats.pred(&format!("{EX}self_p"), 200, 200, 200);
    sl_stats.pred(&format!("{EX}other_q"), 500, 500, 500);
    sl_stats.pred(&format!("{EX}big_r"), 10_000, 10_000, 10_000);
    sl_stats.pair(&format!("{EX}self_p"), &format!("{EX}other_q"), 2);
    let sl_arc: Arc<dyn StatisticsProvider + Send + Sync> = Arc::new(sl_stats);
    let sl_plan = explain(
        &empty_ds,
        &format!("SELECT ?x ?y ?z WHERE {{ ?x <{EX}self_p> ?x . ?x <{EX}other_q> ?y . ?x <{EX}big_r> ?z }}"),
        sl_arc,
    );
    assert!(
        sl_plan.find("other_q").unwrap() < sl_plan.find("big_r").unwrap(),
        "self-loop ROLE_BOTH must still join via S-S pair_count: {sl_plan}"
    );
    let sl_json: serde_json::Value = serde_json::from_str(&sl_plan).unwrap();
    let j_sl = sl_json["input"]["left"]["est_rows"]
        .as_f64()
        .unwrap_or(999.0);
    assert!(
        j_sl <= 5.0,
        "self-loop S-S pair_count=2 should tighten j1 est_rows: {j_sl}"
    );

    // var_domains 合并后不被 joined_card 钳位
    let j_dom = estimate_join_cbo(
        &mk_est(100.0, 10_000.0, "p_left", ROLE_SUBJ),
        &mk_est(100.0, 20_000.0, "p_right", ROLE_SUBJ),
        &[Variable("x".into())],
        &ctx_so,
    );
    let kept_dom = j_dom
        .var_domains
        .iter()
        .find(|(v, _)| v.0 == "x")
        .map(|(_, d)| *d)
        .unwrap_or(0.0);
    assert!(
        kept_dom >= 10_000.0,
        "var_domains must not be clamped by joined_card ({}): {kept_dom}",
        j_dom.cardinality
    );
}

#[test]
fn t_spq_02_vec_inl_small_root_multistage_fanout_parallel_guards_and_lease() {
    let dir = tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 21302).unwrap());
    let mem = MemoryDataset::new(21302);
    {
        let mut dt = ds.begin_write().unwrap();
        let mut mt = mem.begin_write().unwrap();
        let mut insert_both = |s: Term, p: &str, o: Term| {
            let q = Quad::triple(s, nn(p), o);
            dt.insert(&q).unwrap();
            mt.insert(&q).unwrap();
        };
        // 10 个根行（< 4096）× 250 中间节点 = 2,500 pairs（>= 2 * BATCH_CAP = 2048，触发单层并行扇出）。
        for s_idx in 0..10i64 {
            let s = iri(&format!("{EX}s/{s_idx}"));
            insert_both(
                s.clone(),
                &format!("{EX}seed"),
                iri(&format!("{EX}SeedTag")),
            );
            for m_idx in 0..250i64 {
                let id = s_idx * 250 + m_idx;
                let m = iri(&format!("{EX}m/{id}"));
                insert_both(s.clone(), &format!("{EX}mid"), m.clone());
                insert_both(m.clone(), &format!("{EX}val"), int_lit(id * 2));
                insert_both(m.clone(), &format!("{EX}val"), int_lit(id * 2 + 1));
                if id % 5 == 0 {
                    insert_both(m, &format!("{EX}opt"), int_lit(id % 11));
                }
            }
        }
        dt.commit().unwrap();
        mt.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let mut f_stats = MockStats::default();
    f_stats.pred(&format!("{EX}seed"), 10, 10, 1);
    f_stats.pred(&format!("{EX}mid"), 2_500, 10, 2_500);
    f_stats.pred(&format!("{EX}val"), 500_000, 500_000, 500_000);
    f_stats.pred(&format!("{EX}opt"), 500_000, 500_000, 500_000);
    f_stats.pair(&format!("{EX}seed"), &format!("{EX}mid"), 10);
    let stats: Arc<dyn StatisticsProvider + Send + Sync> = Arc::new(f_stats);
    let cfg = ExecConfig {
        stats: Some(Arc::clone(&stats)),
        ..Default::default()
    };
    let run_both = |sparql: &str, pool: &Arc<GlobalQueryMemoryPool>| {
        let alg = algebra::translate(&parse_query(sparql).unwrap()).unwrap();
        let lease = pool.try_acquire_lease().unwrap();
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(30),
            timeout_ms: 30_000,
            cancel: None,
            max_records: 200_000,
            memory_lease: lease,
        });
        let got_disk = match execute_query_with_config(ds.as_ref(), &alg, &cfg).unwrap() {
            QueryResult::Select(rows) => canon_rows(&rows),
            other => panic!("expected SELECT, got {other:?}"),
        };
        drop(_guard);
        assert_eq!(
            pool.used_bytes(),
            0,
            "GlobalQueryMemoryPool leaked after query"
        );
        let got_mem = match execute_query_with_config(&mem, &alg, &cfg).unwrap() {
            QueryResult::Select(rows) => canon_rows(&rows),
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(got_disk, got_mem);
        got_disk
    };

    let pool = Arc::new(GlobalQueryMemoryPool::from_mb(32));

    // 1. 纯 IndexScan + 2x IndexNestedLoop（seed -> mid -> val），禁用 IndexRangeScan / HashJoin。
    let q_main = format!(
        "SELECT ?s ?m ?v WHERE {{ \
            ?s <{EX}seed> <{EX}SeedTag> . \
            ?s <{EX}mid> ?m . \
            ?m <{EX}val> ?v . \
            FILTER(?v != 99999) \
        }}"
    );
    let main_plan = explain_plan(
        ds.as_ref(),
        &algebra::translate(&parse_query(&q_main).unwrap()).unwrap(),
        &cfg,
    )
    .unwrap();
    assert!(
        !main_plan.contains("IndexRangeScan"),
        "q_main must stay pure IndexScan (no IndexRangeScan): {main_plan}"
    );
    assert!(
        !main_plan.contains("HashBuildLeftProbeRight"),
        "q_main must stay pure INL (no HashJoin): {main_plan}"
    );
    assert_eq!(
        main_plan.matches("IndexNestedLoop").count(),
        2,
        "q_main must have 2 IndexNestedLoop stages: {main_plan}"
    );
    let rows_main = run_both(&q_main, &pool);
    assert_eq!(rows_main.len(), 5_000);

    // 2. limit_hint（跳过扇出并行）与带 left_expr 的 LeftJoin。
    let q_lim = format!("{q_main} LIMIT 50");
    let alg_lim = algebra::translate(&parse_query(&q_lim).unwrap()).unwrap();
    let _g_lim = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(30),
        timeout_ms: 30_000,
        cancel: None,
        max_records: 200_000,
        memory_lease: pool.try_acquire_lease().unwrap(),
    });
    let lim_res = match execute_query_with_config(ds.as_ref(), &alg_lim, &cfg).unwrap() {
        QueryResult::Select(r) => r,
        other => panic!("expected SELECT, got {other:?}"),
    };
    drop(_g_lim);
    assert_eq!(lim_res.len(), 50);
    assert_eq!(pool.used_bytes(), 0);

    let q_opt = format!(
        "SELECT ?s ?m ?v ?o WHERE {{ \
            ?s <{EX}seed> <{EX}SeedTag> . \
            ?s <{EX}mid> ?m . \
            ?m <{EX}val> ?v . \
            OPTIONAL {{ ?m <{EX}opt> ?o . FILTER(?o != 999) }} \
        }}"
    );
    let rows_opt = run_both(&q_opt, &pool);
    assert_eq!(rows_opt.len(), 5_000);

    // 3. 并发压测（6 线程共享 DiskDataset 与 GlobalQueryMemoryPool）。
    let shared_pool = Arc::new(GlobalQueryMemoryPool::from_mb(64));
    let expected = Arc::new(rows_main);
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let ds_c = Arc::clone(&ds);
            let pool_c = Arc::clone(&shared_pool);
            let exp_c = Arc::clone(&expected);
            let q_c = q_main.clone();
            let stats_c = Arc::clone(&stats);
            thread::spawn(move || {
                let cfg_c = ExecConfig {
                    stats: Some(stats_c),
                    ..Default::default()
                };
                let alg = algebra::translate(&parse_query(&q_c).unwrap()).unwrap();
                let _g = set_query_guard(QueryGuard {
                    deadline: WallInstant::now() + Duration::from_secs(30),
                    timeout_ms: 30_000,
                    cancel: None,
                    max_records: 200_000,
                    memory_lease: pool_c.try_acquire_lease().unwrap(),
                });
                let got = match execute_query_with_config(ds_c.as_ref(), &alg, &cfg_c).unwrap() {
                    QueryResult::Select(rows) => canon_rows(&rows),
                    other => panic!("expected SELECT, got {other:?}"),
                };
                assert_eq!(got, *exp_c);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(shared_pool.used_bytes(), 0, "concurrent pool leaked");

    // 4. 取消中止路径必须干净退出且零泄漏。
    let alg_abort = algebra::translate(&parse_query(&q_main).unwrap()).unwrap();
    let _g_abort = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(30),
        timeout_ms: 30_000,
        cancel: Some(Arc::new(AtomicBool::new(true))),
        max_records: 200_000,
        memory_lease: pool.try_acquire_lease().unwrap(),
    });
    assert!(execute_query_with_config(ds.as_ref(), &alg_abort, &cfg).is_err());
    drop(_g_abort);
    assert_eq!(pool.used_bytes(), 0, "aborted query leaked lease");
}
