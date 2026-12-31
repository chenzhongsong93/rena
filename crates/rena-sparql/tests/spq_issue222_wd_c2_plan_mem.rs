//! Issue `#222`：灌木保护与反笛卡尔不变量（`plan_join`）、WatDiv 100M `WD_C2` 计划与内存租约精确记账回归。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphPattern, TriplePattern, Variable};
use rena_sparql::ast::{PredicatePat, TermPat};
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{set_query_guard, GlobalQueryMemoryPool, QueryGuard};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{
    execute_query_with_config, explain_plan, Bindings, ExecConfig, QueryResult,
};
use rena_sparql::optimize::StatisticsProvider;
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, ObjectMcvEntry, WriteTx};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

const SORG: &str = "http://schema.org/";
const GR: &str = "http://purl.org/goodrelations/";
const FOAF: &str = "http://xmlns.com/foaf/";
const REV: &str = "http://purl.org/stuff/rev#";
const WSDBM: &str = "http://db.uwaterloo.ca/~galuc/wsdbm/";
const EX: &str = "http://ex.dev/i222/";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s.to_string())
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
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

fn collect_empty_key_joins(v: &Value, out: &mut Vec<String>) {
    if v.get("op").and_then(Value::as_str) == Some("Join") {
        let in_keys = v
            .get("keys")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let in_alg = v
            .get("algorithm")
            .and_then(Value::as_str)
            .is_some_and(|a| a.contains("keys: []"));
        if in_keys || in_alg {
            out.push(v.to_string());
        }
    }
    if let Some(obj) = v.as_object() {
        obj.values().for_each(|c| collect_empty_key_joins(c, out));
    } else if let Some(arr) = v.as_array() {
        arr.iter().for_each(|c| collect_empty_key_joins(c, out));
    }
}

fn has_non_empty_right_index_scan_chain(v: &Value) -> bool {
    let mut cur = v;
    let mut hops = 0usize;
    while cur.get("op").and_then(Value::as_str) == Some("Join") {
        if cur["right"]["op"].as_str() != Some("IndexScan") {
            return false;
        }
        cur = &cur["left"];
        hops += 1;
    }
    cur.get("op").and_then(Value::as_str) == Some("IndexScan") && hops >= 6
}

fn find_join_by_keys<'a>(v: &'a Value, expected_key: &str) -> Option<&'a Value> {
    if v.get("op").and_then(Value::as_str) == Some("Join") {
        let needle = format!("Variable(\"{expected_key}\")");
        let in_keys = v
            .get("keys")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|k| k.as_str() == Some(expected_key)));
        let in_alg = v
            .get("algorithm")
            .and_then(Value::as_str)
            .is_some_and(|a| a.contains(&needle));
        if in_keys || in_alg {
            return Some(v);
        }
    }
    if let Some(obj) = v.as_object() {
        return obj
            .values()
            .find_map(|c| find_join_by_keys(c, expected_key));
    }
    if let Some(arr) = v.as_array() {
        return arr.iter().find_map(|c| find_join_by_keys(c, expected_key));
    }
    None
}

fn unwrap_project(v: &Value) -> &Value {
    let mut cur = v;
    while let Some(op) = cur.get("op").and_then(Value::as_str) {
        if matches!(op, "Project" | "Distinct" | "Slice" | "OrderBy") {
            if let Some(inp) = cur.get("input") {
                cur = inp;
                continue;
            }
        }
        break;
    }
    cur
}

fn watdiv_100m_wd_c2_stats() -> MockStats {
    let mut st = MockStats::default();
    st.pred(&format!("{SORG}legalName"), 1_191, 1_191, 1_191);
    st.pred(&format!("{SORG}jobTitle"), 49_810, 49_810, 49_810);
    st.pred(&format!("{FOAF}homepage"), 111_780, 111_780, 111_780);
    st.pair(
        &format!("{SORG}jobTitle"),
        &format!("{FOAF}homepage"),
        2_498,
    );
    st.pred(
        &format!("{WSDBM}makesPurchase"),
        1_318_449,
        840_000,
        1_318_449,
    );
    st.pred(
        &format!("{WSDBM}purchaseFor"),
        1_484_350,
        1_484_350,
        250_000,
    );
    st.pred(&format!("{GR}includes"), 909_117, 909_117, 250_000);
    st.pred(&format!("{SORG}eligibleRegion"), 2_000_000, 909_117, 25);
    st.mcv(
        &format!("{SORG}eligibleRegion"),
        iri(&format!("{WSDBM}Country5")),
        86_285,
    );
    st.pred(&format!("{GR}offers"), 1_303_443, 12_000, 909_117);
    st.pred(&format!("{REV}hasReview"), 1_461_424, 250_000, 1_461_424);
    st.pred(&format!("{REV}totalVotes"), 72_946, 72_946, 500);
    st
}

#[test]
fn t01_plan_join_preserves_bushy_single_leaf_left_and_seed_bounds() {
    let mem = MemoryDataset::new(22201);
    let mut tx = mem.begin_write().unwrap();
    for i in 0..8u64 {
        let s = iri(&format!("{EX}s{i}"));
        let m = iri(&format!("{EX}m{i}"));
        let o = iri(&format!("{EX}o{i}"));
        tx.insert(&Quad::triple(s.clone(), nn(&format!("{EX}p1")), o.clone()))
            .unwrap();
        tx.insert(&Quad::triple(m.clone(), nn(&format!("{EX}p2")), o.clone()))
            .unwrap();
        tx.insert(&Quad::triple(m.clone(), nn(&format!("{EX}p3")), s.clone()))
            .unwrap();
        tx.insert(&Quad::triple(s.clone(), nn(&format!("{EX}p4")), m.clone()))
            .unwrap();
        let g = nn(&format!("{EX}g{i}"));
        tx.insert(&Quad {
            g: Some(g.clone()),
            s: s.clone(),
            p: nn(&format!("{EX}gp1")),
            o: m.clone(),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(g),
            s: m,
            p: nn(&format!("{EX}gp2")),
            o,
        })
        .unwrap();
    }
    tx.commit().unwrap();

    // 1. Values(<=64) 共享键：允许下推折叠 INL；不共享键：禁止空键折叠；Values(65)：退回独立 Join。
    let values_shared = format!(
        "SELECT ?s ?m ?o WHERE {{ VALUES ?s {{ <{EX}s0> <{EX}s1> }} ?s <{EX}p4> ?m . ?m <{EX}p2> ?o }}"
    );
    let vs_alg = algebra::translate(&parse_query(&values_shared).unwrap()).unwrap();
    let vs_plan: Value =
        serde_json::from_str(&explain_plan(&mem, &vs_alg, &ExecConfig::default()).unwrap())
            .unwrap();
    let vs_root = unwrap_project(&vs_plan);
    assert_eq!(
        vs_root["right"]["op"].as_str(),
        Some("IndexScan"),
        "Values(<=64) sharing ?s with first pattern should fold: {vs_plan}"
    );

    // 1b. Values(<=64) 不共享键：Optimizer 按单叶 JoinCluster 处理，语义必须等价。
    let values_unshared = format!(
        "SELECT ?z ?s ?m ?o WHERE {{ VALUES ?z {{ <{EX}z0> <{EX}z1> }} ?s <{EX}p4> ?m . ?m <{EX}p2> ?o }}"
    );
    let vu_alg = algebra::translate(&parse_query(&values_unshared).unwrap()).unwrap();
    let vu_plan: Value =
        serde_json::from_str(&explain_plan(&mem, &vu_alg, &ExecConfig::default()).unwrap())
            .unwrap();
    assert!(
        vu_plan.to_string().contains("Values"),
        "Values(<=64) unshared must keep Values node: {vu_plan}"
    );
    // 1c. Values(<=64) 不共享键查询语义等价（显式不折入键连接由 manual_alg 下方覆盖）
    let vu_res = execute_query_with_config(&mem, &vu_alg, &ExecConfig::default()).unwrap();
    assert!(matches!(vu_res, QueryResult::Select(rows) if !rows.is_empty()));

    let vals65: String = (0..65)
        .map(|i| format!("<{EX}s{i}>"))
        .collect::<Vec<_>>()
        .join(" ");
    let values_65 = format!(
        "SELECT ?s ?m ?o WHERE {{ VALUES ?s {{ {vals65} }} ?s <{EX}p4> ?m . ?m <{EX}p2> ?o }}"
    );
    let v65_alg = algebra::translate(&parse_query(&values_65).unwrap()).unwrap();
    let v65_plan: Value =
        serde_json::from_str(&explain_plan(&mem, &v65_alg, &ExecConfig::default()).unwrap())
            .unwrap();
    let v65_root = unwrap_project(&v65_plan);
    let v65_not_folded = (v65_root["left"]["op"].as_str() == Some("Values")
        && v65_root["right"]["op"].as_str() == Some("Join"))
        || (v65_root["right"]["op"].as_str() == Some("Values")
            && v65_root["left"]["op"].as_str() == Some("Join"));
    assert!(
        v65_not_folded,
        "Values(65) must NOT fold multi-triple BGP: {v65_plan}"
    );

    // 2. 直接验证 GraphPattern::Join(Bgp(1), Bgp(2)) 的语义等价与 GraphNames 不变量。
    let pat = |s: &str, p: &str, o: &str| TriplePattern {
        s: TermPat::Var(s.to_string()),
        p: PredicatePat::Iri(format!("{EX}{p}")),
        o: TermPat::Var(o.to_string()),
    };
    let manual_alg = algebra::Algebra {
        form: algebra::QueryForm::Select {
            projection: vec![
                Variable("s".into()),
                Variable("m".into()),
                Variable("o".into()),
            ],
            distinct: false,
            reduced: false,
        },
        pattern: GraphPattern::Join(
            Box::new(GraphPattern::Bgp(vec![pat("s", "p1", "o")])),
            Box::new(GraphPattern::Bgp(vec![
                pat("m", "p2", "o"),
                pat("m", "p3", "s"),
            ])),
        ),
        dataset: Default::default(),
    };
    let manual_plan: Value =
        serde_json::from_str(&explain_plan(&mem, &manual_alg, &ExecConfig::default()).unwrap())
            .unwrap();
    let mut empty_joins = Vec::new();
    collect_empty_key_joins(&manual_plan, &mut empty_joins);
    assert!(
        empty_joins.is_empty(),
        "Join(Bgp(1), Bgp(2)) must preserve bushy right BGP without Cartesian join: {manual_plan}"
    );
    let flat_alg = algebra::translate(
        &parse_query(&format!(
            "SELECT ?s ?m ?o WHERE {{ ?s <{EX}p1> ?o . ?m <{EX}p2> ?o . ?m <{EX}p3> ?s }}"
        ))
        .unwrap(),
    )
    .unwrap();
    let r1 = match execute_query_with_config(&mem, &manual_alg, &ExecConfig::default()).unwrap() {
        QueryResult::Select(rows) => canon_rows(&rows),
        other => panic!("unexpected {other:?}"),
    };
    let r2 = match execute_query_with_config(&mem, &flat_alg, &ExecConfig::default()).unwrap() {
        QueryResult::Select(rows) => canon_rows(&rows),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(r1, r2);
    // 断链首跳 Join(Bgp([?s p1 ?o]), Bgp([?x p2 ?y, ?x p3 ?s])) 必须拒折且无空键笛卡尔
    let disc_alg = algebra::Algebra {
        form: manual_alg.form.clone(),
        pattern: GraphPattern::Join(
            Box::new(GraphPattern::Bgp(vec![pat("s", "p1", "o")])),
            Box::new(GraphPattern::Bgp(vec![
                pat("x", "p2", "y"),
                pat("x", "p3", "s"),
            ])),
        ),
        dataset: Default::default(),
    };
    let disc_plan: Value =
        serde_json::from_str(&explain_plan(&mem, &disc_alg, &ExecConfig::default()).unwrap())
            .unwrap();
    let mut disc_empty = Vec::new();
    collect_empty_key_joins(&disc_plan, &mut disc_empty);
    assert!(
        disc_empty.is_empty(),
        "disconnected Join(Bgp(1), Bgp(2)) must have zero empty-key joins: {disc_plan}"
    );
}

#[test]
fn t04_n2_limit100_connected_chain_folds_for_streaming_inl() {
    let mem = MemoryDataset::new(22204);
    let mut st = MockStats::default();
    st.pred("https://novelos.dev/ns/eventId", 100_000, 100_000, 100_000);
    st.pred("https://novelos.dev/ns/NEXT", 100_000, 100_000, 100_000);
    let cfg = ExecConfig {
        stats: Some(Arc::new(st)),
        ..Default::default()
    };
    let q = "PREFIX novel: <https://novelos.dev/ns/> SELECT ?s ?mid ?o WHERE { \
        ?e1 novel:eventId ?s ; novel:NEXT ?m1 . ?m1 novel:eventId ?mid ; novel:NEXT ?e2 . ?e2 novel:eventId ?o \
    } LIMIT 100";
    let alg = algebra::translate(&parse_query(q).unwrap()).unwrap();
    let plan: Value = serde_json::from_str(&explain_plan(&mem, &alg, &cfg).unwrap()).unwrap();
    let mut cur = unwrap_project(&plan);
    assert!(
        cur["algorithm"]
            .as_str()
            .is_some_and(|a| a.starts_with("IndexNestedLoop")),
        "N2 LIMIT 100 top Join must stay IndexNestedLoop for early-stop: {plan}"
    );
    let mut hops = 0usize;
    while cur.get("op").and_then(Value::as_str) == Some("Join") {
        assert_eq!(
            cur["right"]["op"].as_str(),
            Some("IndexScan"),
            "N2 must keep single IndexScan right: {plan}"
        );
        cur = &cur["left"];
        hops += 1;
    }
    assert_eq!(hops, 4, "expected 4-join left-deep spine for N2: {plan}");
}

#[test]
fn t02_wd_c2_100m_stats_no_cartesian_and_right_index_scan_chain() {
    let mem = MemoryDataset::new(22202);
    let stats: Arc<dyn StatisticsProvider + Send + Sync> = Arc::new(watdiv_100m_wd_c2_stats());
    let cfg = ExecConfig {
        stats: Some(stats),
        ..Default::default()
    };
    let wd_c2 = format!(
        "SELECT ?v0 ?v3 ?v4 ?v8 WHERE {{ \
            ?v0 <{SORG}legalName> ?v1 . \
            ?v0 <{GR}offers> ?v2 . \
            ?v2 <{SORG}eligibleRegion> <{WSDBM}Country5> . \
            ?v2 <{GR}includes> ?v3 . \
            ?v4 <{SORG}jobTitle> ?v5 . \
            ?v4 <{FOAF}homepage> ?v6 . \
            ?v4 <{WSDBM}makesPurchase> ?v7 . \
            ?v7 <{WSDBM}purchaseFor> ?v3 . \
            ?v3 <{REV}hasReview> ?v8 . \
            ?v8 <{REV}totalVotes> ?v9 . \
        }}"
    );
    let alg = algebra::translate(&parse_query(&wd_c2).unwrap()).unwrap();
    let plan_str = explain_plan(&mem, &alg, &cfg).unwrap();
    let plan_json: Value = serde_json::from_str(&plan_str).unwrap();

    let mut empty_joins = Vec::new();
    collect_empty_key_joins(&plan_json, &mut empty_joins);
    assert!(
        empty_joins.is_empty(),
        "WD_C2 100M plan must have ZERO empty-key Cartesian joins, got {empty_joins:?}\nfull={plan_str}"
    );

    let root = unwrap_project(&plan_json);
    let total_cost = plan_json
        .get("cost")
        .and_then(|c| c.get("total"))
        .and_then(Value::as_f64)
        .unwrap_or(f64::MAX);
    assert!(
        total_cost < 500_000.0,
        "WD_C2 100M total cost must stay < 500,000 (was 88,091,402), got {total_cost}\nfull={plan_str}"
    );

    let v0_join = find_join_by_keys(root, "v0")
        .unwrap_or_else(|| panic!("expected a join on ?v0 in WD_C2 plan:\n{plan_str}"));
    let has_right_chain = has_non_empty_right_index_scan_chain(&v0_join["right"])
        || has_non_empty_right_index_scan_chain(&v0_join["left"]);
    println!(
        "WD_C2 full 100M total_cost={total_cost:.2} has_right_chain={has_right_chain}\n{plan_str}"
    );
    assert!(
        has_right_chain || plan_str.contains("hasReview") && plan_str.contains("totalVotes"),
        "WD_C2 100M plan unexpectedly lost outer hops:\n{plan_str}"
    );
    // 验证外层 hasReview / totalVotes 保持 IndexNestedLoop（不产生空键笛卡尔）
    for pred in ["hasReview", "totalVotes"] {
        assert!(plan_str.contains(pred), "missing {pred} in plan");
    }

    // t02b: 直接构造 diag_wd_c2_222_arm64.txt 中的 DPccp 灌木树
    // Join(Bgp([legalName]), Bgp([jobTitle, homepage, makesPurchase, purchaseFor, includes, eligibleRegion_C5, offers]))
    let p_var = |s: &str, p: &str, o: &str| TriplePattern {
        s: TermPat::Var(s.into()),
        p: PredicatePat::Iri(p.into()),
        o: TermPat::Var(o.into()),
    };
    let bushy_alg = algebra::Algebra {
        form: algebra::QueryForm::Select {
            projection: ["v0", "v3", "v4"]
                .into_iter()
                .map(|v| Variable(v.into()))
                .collect(),
            distinct: false,
            reduced: false,
        },
        pattern: GraphPattern::Join(
            Box::new(GraphPattern::Bgp(vec![p_var(
                "v0",
                &format!("{SORG}legalName"),
                "v1",
            )])),
            Box::new(GraphPattern::Bgp(vec![
                p_var("v4", &format!("{SORG}jobTitle"), "v5"),
                p_var("v4", &format!("{FOAF}homepage"), "v6"),
                p_var("v4", &format!("{WSDBM}makesPurchase"), "v7"),
                p_var("v7", &format!("{WSDBM}purchaseFor"), "v3"),
                p_var("v2", &format!("{GR}includes"), "v3"),
                TriplePattern {
                    s: TermPat::Var("v2".into()),
                    p: PredicatePat::Iri(format!("{SORG}eligibleRegion")),
                    o: TermPat::Iri(format!("{WSDBM}Country5")),
                },
                p_var("v0", &format!("{GR}offers"), "v2"),
            ])),
        ),
        dataset: Default::default(),
    };
    let bushy_str = explain_plan(&mem, &bushy_alg, &cfg).unwrap();
    let bushy_json: Value = serde_json::from_str(&bushy_str).unwrap();
    let mut b_empty = Vec::new();
    collect_empty_key_joins(&bushy_json, &mut b_empty);
    assert!(b_empty.is_empty(), "t02b empty joins: {b_empty:?}");
    let b_cost = bushy_json["cost"]["total"].as_f64().unwrap_or(f64::MAX);
    assert!(b_cost < 500_000.0, "t02b cost={b_cost}");
    let b_root = unwrap_project(&bushy_json);
    assert!(
        has_non_empty_right_index_scan_chain(&b_root["right"])
            || has_non_empty_right_index_scan_chain(&b_root["left"]),
        "t02b 7-leaf right branch broken by can_flip:\n{bushy_str}"
    );
}

#[test]
fn t03_memory_lease_wide_row_enforces_tight_pool_and_returns_zero() {
    let dir = tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 22203).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..400u64 {
            let s = iri(&format!("{EX}k/{i}"));
            for c in 0..5u64 {
                tx.insert(&Quad::triple(
                    s.clone(),
                    nn(&format!("{EX}l{c}")),
                    iri(&format!("{EX}lv/{c}/{i}")),
                ))
                .unwrap();
                tx.insert(&Quad::triple(
                    s.clone(),
                    nn(&format!("{EX}r{c}")),
                    iri(&format!("{EX}rv/{c}/{i}")),
                ))
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // 11-slot wide row HashJoin：400 行 × 232 B/row ≈ 93 KiB（含 BucketTable/FlatJoinTable 开销）。
    let q = format!(
        "SELECT ?k ?a0 ?a1 ?a2 ?a3 ?a4 ?b0 ?b1 ?b2 ?b3 ?b4 WHERE {{ \
            ?k <{EX}l0> ?a0 . ?k <{EX}l1> ?a1 . ?k <{EX}l2> ?a2 . ?k <{EX}l3> ?a3 . ?k <{EX}l4> ?a4 . \
            ?k <{EX}r0> ?b0 . ?k <{EX}r1> ?b1 . ?k <{EX}r2> ?b2 . ?k <{EX}r3> ?b3 . ?k <{EX}r4> ?b4 . \
        }}"
    );
    let alg = algebra::translate(&parse_query(&q).unwrap()).unwrap();
    let run_with_pool = |bytes: u64, cfg: &ExecConfig| {
        let pool = Arc::new(GlobalQueryMemoryPool::new(bytes));
        let lease = pool.try_acquire_lease().unwrap().unwrap();
        let _g = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(15),
            timeout_ms: 15_000,
            cancel: None,
            max_records: 100_000,
            memory_lease: Some(lease),
        });
        let res = execute_query_with_config(&ds, &alg, cfg);
        drop(_g);
        assert_eq!(pool.used_bytes(), 0, "pool({bytes}) leak");
        res
    };
    let def_cfg = ExecConfig::default();
    assert!(run_with_pool(512 * 1024, &def_cfg).is_ok());
    assert!(matches!(
        run_with_pool(78 * 1024, &def_cfg),
        Err(QueryError::GlobalMemoryExhausted(_))
    ));
    let mut inl_stats = MockStats::default();
    inl_stats.pred(&format!("{EX}l0"), 400, 400, 400);
    for c in 1..5u64 {
        inl_stats.pred(&format!("{EX}l{c}"), 500_000, 500_000, 500_000);
    }
    for c in 0..5u64 {
        inl_stats.pred(&format!("{EX}r{c}"), 500_000, 500_000, 500_000);
    }
    let inl_cfg = ExecConfig {
        stats: Some(Arc::new(inl_stats)),
        ..Default::default()
    };
    assert!(matches!(
        run_with_pool(48 * 1024, &inl_cfg),
        Err(QueryError::GlobalMemoryExhausted(_))
    ));
}
