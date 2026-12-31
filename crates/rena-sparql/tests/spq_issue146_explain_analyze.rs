//! Issue `#146`：`EXPLAIN ANALYZE` 实测前序对齐、延迟 `.clone()` 分支、多图累加与 SERVICE 归因测试。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, Expr, GraphName, GraphPattern, TriplePattern};
use rena_sparql::ast::{PredicatePat, TermPat};
use rena_sparql::error::ExprError;
use rena_sparql::exec::physical::{PhysicalOp, ScoreFailurePolicy, ScoreHandle, ScoreResolver};
use rena_sparql::exec::service::ServiceExecutor;
use rena_sparql::exec::{explain_analyze, plan_needs_hnsw, Bindings, ExecConfig};
use rena_sparql::optimize::MemStatsProvider;
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

const EX: &str = "http://ex.dev/";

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

fn analyze_json<D: Dataset>(ds: &D, sparql: &str, cfg: &ExecConfig) -> Value {
    let alg = algebra::translate(&parse_query(sparql).expect("parse")).expect("translate");
    let raw = explain_analyze(ds, &alg, cfg).expect("explain_analyze");
    serde_json::from_str(&raw).expect("valid analyze json")
}

fn assert_all_nodes_have_analyze_fields(node: &Value) {
    for key in [
        "op",
        "est_rows",
        "cost",
        "actual_rows",
        "actual_time_ms",
        "actual_loops",
    ] {
        assert!(node.get(key).is_some(), "missing {key}: {node}");
    }
    for child_key in ["input", "left", "right"] {
        if let Some(child) = node.get(child_key) {
            assert_all_nodes_have_analyze_fields(child);
        }
    }
}

fn find_first_op<'a>(node: &'a Value, op_name: &str) -> Option<&'a Value> {
    if node.get("op").and_then(Value::as_str) == Some(op_name) {
        return Some(node);
    }
    for child_key in ["input", "left", "right"] {
        if let Some(child) = node.get(child_key) {
            if let Some(hit) = find_first_op(child, op_name) {
                return Some(hit);
            }
        }
    }
    None
}

struct MockService;
impl ServiceExecutor for MockService {
    fn execute(&self, _endpoint: &str, _query: &str) -> Result<Vec<Bindings>, ExprError> {
        let b1 = HashMap::from([
            ("x".to_string(), Term::NamedNode(nn(&format!("{EX}s1")))),
            ("r".to_string(), lit("rv1")),
        ]);
        let b2 = HashMap::from([
            ("x".to_string(), Term::NamedNode(nn(&format!("{EX}s2")))),
            ("r".to_string(), lit("rv2")),
        ]);
        Ok(vec![b1, b2])
    }
}

fn seed_analyze_ds() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let s1 = Term::NamedNode(nn(&format!("{EX}s1")));
    let s2 = Term::NamedNode(nn(&format!("{EX}s2")));
    tx.insert(&Quad::triple(
        s1.clone(),
        nn(&format!("{EX}local")),
        lit("l1"),
    ))
    .unwrap();
    tx.insert(&Quad::triple(s2, nn(&format!("{EX}local")), lit("l2")))
        .unwrap();
    tx.insert(&Quad::triple(s1, nn(&format!("{EX}opt")), lit("o1")))
        .unwrap();
    for g in ["g1", "g2", "g3"] {
        tx.insert(&Quad {
            g: Some(nn(&format!("{EX}{g}"))),
            s: Term::NamedNode(nn(&format!("{EX}item/{g}"))),
            p: nn(&format!("{EX}p")),
            o: lit(g),
        })
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

#[test]
fn t07_explain_analyze_deferred_branches_foreach_and_service() {
    let ds = seed_analyze_ds();
    let stats = Arc::new(MemStatsProvider::collect(&ds.default_graph().unwrap()));
    let cfg = ExecConfig {
        stats: Some(stats),
        service_executor: Some(Arc::new(MockService)),
        ..Default::default()
    };

    // LeftJoin + Union 延迟 .clone() 分支
    let q_lj =
        format!("SELECT ?x ?o WHERE {{ ?x <{EX}local> ?l . OPTIONAL {{ ?x <{EX}opt> ?o }} }}");
    let v_lj = analyze_json(&ds, &q_lj, &cfg);
    assert_all_nodes_have_analyze_fields(&v_lj["plan"]);
    assert_eq!(v_lj["summary"]["total_rows_out"].as_u64(), Some(2));
    let lj = find_first_op(&v_lj["plan"], "LeftJoin").expect("LeftJoin");
    assert_eq!(lj["actual_rows"].as_u64(), Some(2));
    assert!(lj["right"]["actual_loops"].as_u64().unwrap_or(0) >= 1);

    let q_u = format!("SELECT ?x WHERE {{ {{ ?x <{EX}opt> ?o }} UNION {{ ?x <{EX}local> ?l }} }}");
    let v_u = analyze_json(&ds, &q_u, &cfg);
    assert_all_nodes_have_analyze_fields(&v_u["plan"]);
    let u = find_first_op(&v_u["plan"], "Union").expect("Union");
    assert_eq!(u["actual_rows"].as_u64(), Some(3));
    assert_eq!(u["left"]["actual_loops"].as_u64(), Some(1));
    assert_eq!(u["right"]["actual_loops"].as_u64(), Some(1));

    // ForEachGraph 多图累加：GRAPH ?g 内含子查询/Slice → Emit ForEachGraph → loops = 3, rows = 3
    let q_fg = format!(
        "SELECT ?g ?x WHERE {{ GRAPH ?g {{ {{ SELECT ?x WHERE {{ ?x <{EX}p> ?y }} LIMIT 5 }} }} }}"
    );
    let v_fg = analyze_json(&ds, &q_fg, &cfg);
    assert_all_nodes_have_analyze_fields(&v_fg["plan"]);
    let fg = find_first_op(&v_fg["plan"], "ForEachGraph").expect("ForEachGraph");
    assert_eq!(fg["input"]["actual_loops"].as_u64(), Some(3));
    assert_eq!(fg["input"]["actual_rows"].as_u64(), Some(3));

    // ServiceJoin 归因：Service 拿到远端 2 行/1 loop，inner 保持 0
    let q_svc = format!(
        "SELECT ?x ?r WHERE {{ ?x <{EX}local> ?l . SERVICE <http://remote.test/ep> {{ ?x <{EX}remote> ?r }} }}"
    );
    let v_svc = analyze_json(&ds, &q_svc, &cfg);
    assert_all_nodes_have_analyze_fields(&v_svc["plan"]);
    let svc = find_first_op(&v_svc["plan"], "Service").expect("Service");
    assert_eq!(svc["actual_loops"].as_u64(), Some(1));
    assert_eq!(svc["actual_rows"].as_u64(), Some(2));
    assert_eq!(svc["input"]["actual_loops"].as_u64(), Some(0));
    assert_eq!(svc["input"]["actual_rows"].as_u64(), Some(0));
}

#[test]
fn t08_explain_analyze_topk_group_hashjoin_semijoin_and_exists_hnsw() {
    let ds = seed_analyze_ds();
    let stats = Arc::new(MemStatsProvider::collect(&ds.default_graph().unwrap()));
    let cfg = ExecConfig {
        stats: Some(stats),
        ..Default::default()
    };

    // TopK 绕过融合快路径：Slice 取 1 行，OrderBy 排出 1 行并从下游扫全 2 行
    let q_tk = format!("SELECT ?x ?l WHERE {{ ?x <{EX}local> ?l }} ORDER BY ?l LIMIT 1");
    let v_tk = analyze_json(&ds, &q_tk, &cfg);
    assert_all_nodes_have_analyze_fields(&v_tk["plan"]);
    let ob = find_first_op(&v_tk["plan"], "OrderBy").expect("OrderBy");
    assert_eq!(ob["actual_rows"].as_u64(), Some(1));
    assert_eq!(ob["input"]["actual_rows"].as_u64(), Some(2));

    // COUNT(*) Group 绕过快路径各自汇报真实行
    let q_grp = format!("SELECT (COUNT(*) AS ?c) WHERE {{ ?x <{EX}local> ?l }}");
    let v_grp = analyze_json(&ds, &q_grp, &cfg);
    let grp = find_first_op(&v_grp["plan"], "Group").expect("Group");
    assert_eq!(grp["actual_rows"].as_u64(), Some(1));
    assert_eq!(grp["input"]["actual_rows"].as_u64(), Some(2));

    // HashJoin 空左支短路（right loops = 0）与非空右支（right loops = 1）
    let q_ehj = format!(
        "SELECT ?s ?c WHERE {{ ?s <{EX}missing> \"none\" . {{ SELECT ?s (COUNT(?l) AS ?c) WHERE {{ ?s <{EX}local> ?l }} GROUP BY ?s }} }}"
    );
    let v_ehj = analyze_json(&ds, &q_ehj, &cfg);
    let ehj = find_first_op(&v_ehj["plan"], "Join").expect("Join");
    assert_eq!(ehj["actual_rows"].as_u64(), Some(0));
    assert_eq!(ehj["right"]["actual_loops"].as_u64(), Some(0));

    let q_hj = format!(
        "SELECT ?s ?c WHERE {{ ?s <{EX}local> ?l . {{ SELECT ?s (COUNT(?o) AS ?c) WHERE {{ ?s <{EX}opt> ?o }} GROUP BY ?s }} }}"
    );
    let v_hj = analyze_json(&ds, &q_hj, &cfg);
    let hj = find_first_op(&v_hj["plan"], "Join").expect("Join");
    assert_eq!(hj["actual_rows"].as_u64(), Some(1));
    assert_eq!(hj["right"]["actual_loops"].as_u64(), Some(1));

    // SemiJoin (EXISTS) + summary 校验
    let q_semi =
        format!("SELECT ?x WHERE {{ ?x <{EX}local> ?l . FILTER EXISTS {{ ?x <{EX}opt> ?o }} }}");
    let v_semi = analyze_json(&ds, &q_semi, &cfg);
    assert_all_nodes_have_analyze_fields(&v_semi["plan"]);
    assert_eq!(v_semi["summary"]["total_rows_out"].as_u64(), Some(1));

    // EXISTS 内含 rena:knn_ann 须触发 HNSW 能力检查
    let exists_ann_op = PhysicalOp::Filter {
        input: Box::new(PhysicalOp::Empty),
        expr: Expr::Exists(Box::new(GraphPattern::Bgp(vec![TriplePattern {
            s: TermPat::Var("x".to_string()),
            p: PredicatePat::Iri("https://rena.dev/fn#knn_ann".to_string()),
            o: TermPat::Literal("1.0,2.0|1".to_string(), None, None, None),
        }]))),
        graph: GraphName::Default,
    };
    assert!(plan_needs_hnsw(&exists_ann_op));
}

#[test]
fn t09_explain_analyze_pipe_bridges_and_knn_ann_children() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let s1 = Term::NamedNode(nn(&format!("{EX}s1")));
        let s2 = Term::NamedNode(nn(&format!("{EX}s2")));
        let s3 = Term::NamedNode(nn(&format!("{EX}s3")));
        for q in [
            Quad::triple(s1.clone(), nn(&format!("{EX}tag")), lit("root")),
            Quad::triple(s1.clone(), nn(&format!("{EX}link")), s2.clone()),
            Quad::triple(s2.clone(), nn(&format!("{EX}link")), s3),
            Quad::triple(s1, nn(rena_storage::hnsw::RENA_EMBEDDING), lit("1.0,0.0")),
            Quad::triple(s2, nn(rena_storage::hnsw::RENA_EMBEDDING), lit("0.0,1.0")),
        ] {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    let stats = Arc::new(MemStatsProvider::collect(&ds.default_graph().unwrap()));
    let resolver: Arc<ScoreResolver> = Arc::new(|model| {
        (model == "m@1").then(|| {
            Arc::new(ScoreHandle {
                call: Arc::new(|cands| Ok(vec![0.9; cands.len()])),
                on_failure: ScoreFailurePolicy::Error,
                timeout_ms: 0,
                max_batch: 8,
                max_candidates: 0,
            })
        })
    });
    let cfg = ExecConfig {
        stats: Some(stats),
        score_registry: Some(resolver),
        ..Default::default()
    };

    // PprPipe：PipeBridgeStream 将子节点实际统计归因至 input
    let q_ppr = format!(
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE {{ \
         ?seed <{EX}tag> \"root\" . ?node rena:ppr \"?seed|0.5\" }}"
    );
    let v_ppr = analyze_json(&ds, &q_ppr, &cfg);
    assert_all_nodes_have_analyze_fields(&v_ppr["plan"]);
    let ppr = find_first_op(&v_ppr["plan"], "PprPipe").expect("PprPipe");
    assert_eq!(ppr["actual_loops"].as_u64(), Some(1));
    assert!(ppr["actual_rows"].as_u64().unwrap_or(0) >= 2);
    assert_eq!(ppr["input"]["actual_loops"].as_u64(), Some(1));
    assert_eq!(ppr["input"]["actual_rows"].as_u64(), Some(1));

    // ScorePipe：PipeBridgeStream 将候选输入流实际行数归因至 input
    let q_sc = format!(
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE {{ \
         ?node <{EX}tag> \"root\" . ?node rena:score \"m@1\" }}"
    );
    let v_sc = analyze_json(&ds, &q_sc, &cfg);
    assert_all_nodes_have_analyze_fields(&v_sc["plan"]);
    let sc = find_first_op(&v_sc["plan"], "ScorePipe").expect("ScorePipe");
    assert_eq!(sc["actual_loops"].as_u64(), Some(1));
    assert_eq!(sc["actual_rows"].as_u64(), Some(1));
    assert_eq!(sc["input"]["actual_loops"].as_u64(), Some(1));
    assert_eq!(sc["input"]["actual_rows"].as_u64(), Some(1));

    // plan_needs_hnsw(op) 为真时 EXPLAIN ANALYZE 走 RowStream 精确归因 KnnAnnScan 与兄弟节点
    let q_knn = format!(
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?t ?rena_score WHERE {{ \
         ?node <{EX}tag> ?t . ?node rena:knn_ann \"1.0,0.0|2\" }}"
    );
    let v_knn = analyze_json(&ds, &q_knn, &cfg);
    assert_all_nodes_have_analyze_fields(&v_knn["plan"]);
    let j = find_first_op(&v_knn["plan"], "Join").expect("Join");
    assert!(j["actual_loops"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(j["actual_rows"].as_u64(), Some(1));
    assert!(j["left"]["actual_loops"].as_u64().unwrap_or(0) >= 1);
    assert!(j["right"]["actual_loops"].as_u64().unwrap_or(0) >= 1);
    let ann = find_first_op(&v_knn["plan"], "KnnAnnScan").expect("KnnAnnScan");
    assert!(ann["actual_loops"].as_u64().unwrap_or(0) >= 1);
    assert!(ann["actual_rows"].as_u64().unwrap_or(0) >= 1);
}
