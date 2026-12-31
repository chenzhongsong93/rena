//! Issue `#212` (`RENA-QUERY-I212-01..04`)：`BSBM_BI1` POS 块级跳跃聚合、
//! `BSBM_E5` 动态范围下推、`DISTINCT` 早半连接与共享属性 Path D、`DistinctTopK` 集成回归锁。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphName};
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{
    set_query_guard, GlobalQueryMemoryPool, QueryGuard, QueryMemoryLease,
};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{
    execute_algebra, execute_query, explain_analyze, Bindings, ExecConfig, QueryResult,
};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::sync::Arc;
use std::time::Duration;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const EX: &str = "http://example.org/";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DBL: &str = "http://www.w3.org/2001/XMLSchema#double";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}
fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}
fn int_lit(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(nn(XSD_INT)),
        lang: None,
        dir: None,
    })
}
fn dbl_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: Some(nn(XSD_DBL)),
        lang: None,
        dir: None,
    })
}
fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}
fn lang_lit(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir: None,
    })
}
fn triple_q(s: Term, p: &str, o: Term) -> Quad {
    Quad {
        s,
        p: nn(p),
        o,
        g: None,
    }
}

fn raw_exec(ds: &impl Dataset, sparql: &str) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    let g = ds.default_graph().expect("default_graph");
    let named: Vec<NamedNode> = g.named_graphs().collect();
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen = std::cell::Cell::new(0u64);
    let ctx = rena_sparql::exec::physical::ExecCtx {
        graph: &g,
        named_graphs: &named,
        service_executor: None,
        union_default: false,
        now_lexical: "2026-12-23T00:00:00Z".into(),
        active_graph: GraphName::Default,
        active_default_graph: None,
        from_default: Vec::new(),
        from_named: Vec::new(),
        exists_evals: &exists_evals,
        max_exists_evals: rena_sparql::exec::physical::MAX_EXISTS_EVALS,
        rows_seen: &rows_seen,
        exec_deadline: std::time::Instant::now() + rena_sparql::exec::physical::MAX_EXEC_WALLCLOCK,
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        score_stats: None,
    };
    let raw_op = rena_sparql::exec::physical::plan(&alg.pattern).expect("raw plan");
    rena_sparql::exec::physical::execute(&raw_op, &ctx).expect("raw exec")
}

fn opt_exec_select(ds: &impl Dataset, sparql: &str) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    match execute_query(ds, &alg).expect("opt exec") {
        QueryResult::Select(rows) => rows,
        _ => panic!("expected SELECT"),
    }
}

fn sort_bindings(mut rows: Vec<Bindings>) -> Vec<Vec<(String, Term)>> {
    let mut out: Vec<Vec<(String, Term)>> = rows
        .drain(..)
        .map(|b| {
            let mut kv: Vec<(String, Term)> = b.into_iter().collect();
            kv.sort_by(|a, b| a.0.cmp(&b.0));
            kv
        })
        .collect();
    out.sort();
    out
}

fn canon_rows_ordered(rows: &[Bindings], vars: &[&str]) -> Vec<Vec<Option<Term>>> {
    rows.iter()
        .map(|b| vars.iter().map(|v| b.get(*v).cloned()).collect())
        .collect()
}

fn assert_ordered_eq(ds: &impl Dataset, sparql: &str, vars: &[&str]) -> Vec<Bindings> {
    let expected = raw_exec(ds, sparql);
    let actual = opt_exec_select(ds, sparql);
    assert_eq!(
        canon_rows_ordered(&actual, vars),
        canon_rows_ordered(&expected, vars),
        "ordered mismatch for query:\n{sparql}"
    );
    // 确认 explain_analyze（旁路新快路径）正常跑完
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let _ = explain_analyze(ds, &alg, &ExecConfig::default()).expect("explain_analyze");
    actual
}

fn assert_unordered_eq(ds: &impl Dataset, sparql: &str) {
    let expected = sort_bindings(raw_exec(ds, sparql));
    let actual = sort_bindings(opt_exec_select(ds, sparql));
    assert_eq!(actual, expected, "unordered mismatch for query:\n{sparql}");
}

fn seed_disk_and_mem(quads: &[Quad]) -> (tempfile::TempDir, DiskDataset, MemoryDataset) {
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 0).unwrap();
    let mem = MemoryDataset::new(0);
    {
        let mut tx = disk.begin_write().unwrap();
        for q in quads {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    {
        let mut tx = mem.begin_write().unwrap();
        for q in quads {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    (dir, disk, mem)
}

#[test]
fn bi1_pos_group_topk_ties_bnode_oid_inversion_and_fallbacks() {
    let mut quads = Vec::new();
    // 刻意先插 z_type 再插 a_type，使 o_id 顺序与 IRI 字典序相反
    for i in 0..5 {
        quads.push(triple_q(
            iri(&format!("{EX}sz{i}")),
            RDF_TYPE,
            iri(&format!("{EX}ZType")),
        ));
    }
    for i in 0..5 {
        quads.push(triple_q(
            iri(&format!("{EX}sa{i}")),
            RDF_TYPE,
            iri(&format!("{EX}AType")),
        ));
    }
    // 空白节点同计数（按 sparql_term_cmp 必须排在 IRI 之前）
    for i in 0..5 {
        quads.push(triple_q(
            iri(&format!("{EX}sb{i}")),
            RDF_TYPE,
            Term::BlankNode("btie".into()),
        ));
    }
    // 更大计数胜出组 + 尾组
    for i in 0..8 {
        quads.push(triple_q(
            iri(&format!("{EX}sw{i}")),
            RDF_TYPE,
            iri(&format!("{EX}TopType")),
        ));
    }
    quads.push(triple_q(
        iri(&format!("{EX}s_single")),
        RDF_TYPE,
        iri(&format!("{EX}Minor")),
    ));
    // 自环 (?x a ?x) 不影响非自环，但测试自环查询须正确回退
    quads.push(triple_q(
        iri(&format!("{EX}Self")),
        RDF_TYPE,
        iri(&format!("{EX}Self")),
    ));

    let (_dir, disk, mem) = seed_disk_and_mem(&quads);
    // 多冷段 + 热增删：先 checkpoint，再写入/删除一批数据
    disk.checkpoint().unwrap();
    {
        let mut tx = disk.begin_write().unwrap();
        tx.remove(&triple_q(
            iri(&format!("{EX}s_single")),
            RDF_TYPE,
            iri(&format!("{EX}Minor")),
        ))
        .unwrap();
        tx.insert(&triple_q(
            iri(&format!("{EX}sw_extra")),
            RDF_TYPE,
            iri(&format!("{EX}TopType")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    {
        let mut tx = mem.begin_write().unwrap();
        tx.remove(&triple_q(
            iri(&format!("{EX}s_single")),
            RDF_TYPE,
            iri(&format!("{EX}Minor")),
        ))
        .unwrap();
        tx.insert(&triple_q(
            iri(&format!("{EX}sw_extra")),
            RDF_TYPE,
            iri(&format!("{EX}TopType")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let q_bi1 = format!(
        "SELECT ?pt (COUNT(?p) AS ?cnt) WHERE {{ ?p <{RDF_TYPE}> ?pt }} GROUP BY ?pt ORDER BY DESC(?cnt) ?pt LIMIT 10"
    );
    let r_disk = assert_ordered_eq(&disk, &q_bi1, &["pt", "cnt"]);
    let r_mem = assert_ordered_eq(&mem, &q_bi1, &["pt", "cnt"]);
    assert_eq!(
        canon_rows_ordered(&r_disk, &["pt", "cnt"]),
        canon_rows_ordered(&r_mem, &["pt", "cnt"])
    );
    // 校验 TopType(9) > btie(5) > AType(5) > ZType(5)
    assert_eq!(r_disk[0].get("pt"), Some(&iri(&format!("{EX}TopType"))));
    assert_eq!(r_disk[1].get("pt"), Some(&Term::BlankNode("btie".into())));
    assert_eq!(r_disk[2].get("pt"), Some(&iri(&format!("{EX}AType"))));
    assert_eq!(r_disk[3].get("pt"), Some(&iri(&format!("{EX}ZType"))));

    // ASC + OFFSET/LIMIT + 无 OrderBy + COUNT(DISTINCT) + 自环
    let q_asc = format!(
        "SELECT ?pt (COUNT(*) AS ?cnt) WHERE {{ ?p <{RDF_TYPE}> ?pt }} GROUP BY ?pt ORDER BY ASC(?cnt) DESC(?pt) LIMIT 2 OFFSET 1"
    );
    assert_ordered_eq(&disk, &q_asc, &["pt", "cnt"]);
    let q_no_ord =
        format!("SELECT ?pt (COUNT(?p) AS ?cnt) WHERE {{ ?p <{RDF_TYPE}> ?pt }} GROUP BY ?pt");
    assert_unordered_eq(&disk, &q_no_ord);
    let q_distinct = format!(
        "SELECT ?pt (COUNT(DISTINCT ?p) AS ?cnt) WHERE {{ ?p <{RDF_TYPE}> ?pt }} GROUP BY ?pt ORDER BY DESC(?cnt) ?pt LIMIT 5"
    );
    assert_ordered_eq(&disk, &q_distinct, &["pt", "cnt"]);
    let q_self = format!(
        "SELECT ?x (COUNT(?x) AS ?cnt) WHERE {{ ?x <{RDF_TYPE}> ?x }} GROUP BY ?x ORDER BY DESC(?cnt) ?x LIMIT 5"
    );
    assert_ordered_eq(&disk, &q_self, &["x", "cnt"]);

    // 含 @lang 字面量宾语时必须无损回退并保持精确
    let mut tx = disk.begin_write().unwrap();
    tx.insert(&triple_q(
        iri(&format!("{EX}sl1")),
        RDF_TYPE,
        lang_lit("cat", "en"),
    ))
    .unwrap();
    tx.insert(&triple_q(
        iri(&format!("{EX}sl2")),
        RDF_TYPE,
        lang_lit("cat", "EN"),
    ))
    .unwrap();
    tx.commit().unwrap();
    assert_ordered_eq(&disk, &q_bi1, &["pt", "cnt"]);

    // 内存池紧缩预算下仍精确无 OOM（触发 max_groups 夹紧回退或有界运行）
    let pool = Arc::new(GlobalQueryMemoryPool::new(512 * 1024));
    let lease: Option<Arc<QueryMemoryLease>> = pool.try_acquire_lease().unwrap();
    {
        let _g = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 100_000,
            memory_lease: lease.clone(),
        });
        let r_bounded = opt_exec_select(&disk, &q_bi1);
        assert_eq!(
            canon_rows_ordered(&r_bounded, &["pt", "cnt"]),
            canon_rows_ordered(&raw_exec(&disk, &q_bi1), &["pt", "cnt"])
        );
    }
    drop(lease);
    assert_eq!(pool.used_bytes(), 0);
}

#[test]
fn e5_dyn_range_filter_edge_numerics_static_errors_and_s_conflict() {
    let p_feat = format!("{EX}productFeature");
    let p_num1 = format!("{EX}productPropertyNumeric1");
    let p_tag = format!("{EX}tag");
    let prod1 = format!("{EX}Product1");
    let mut quads = vec![
        triple_q(iri(&prod1), &p_feat, iri(&format!("{EX}F1"))),
        triple_q(iri(&prod1), &p_feat, iri(&format!("{EX}F2"))),
        triple_q(iri(&prod1), &p_num1, int_lit(500)),
        triple_q(iri(&prod1), RDFS_LABEL, str_lit("origin")),
        triple_q(iri(&prod1), &p_tag, iri(&format!("{EX}Small"))),
    ];
    for i in 2..=80 {
        let pi = format!("{EX}Product{i}");
        quads.push(triple_q(
            iri(&pi),
            RDFS_LABEL,
            str_lit(&format!("label-{i:03}")),
        ));
        quads.push(triple_q(iri(&pi), &p_num1, int_lit(300 + i * 5)));
        if i % 2 == 0 {
            quads.push(triple_q(iri(&pi), &p_feat, iri(&format!("{EX}F1"))));
        } else {
            quads.push(triple_q(iri(&pi), &p_feat, iri(&format!("{EX}F9"))));
        }
        quads.push(triple_q(iri(&pi), &p_tag, iri(&format!("{EX}Big"))));
    }
    // 边界数值：-0.0、+0.0、NaN、非数值字符串
    quads.push(triple_q(
        iri(&format!("{EX}PZeroPos")),
        &p_num1,
        dbl_lit("+0.0"),
    ));
    quads.push(triple_q(
        iri(&format!("{EX}PZeroNeg")),
        &p_num1,
        dbl_lit("-0.0"),
    ));
    quads.push(triple_q(iri(&format!("{EX}PNaN")), &p_num1, dbl_lit("NaN")));
    quads.push(triple_q(
        iri(&format!("{EX}PStr")),
        &p_num1,
        str_lit("oops"),
    ));
    quads.push(triple_q(
        iri(&format!("{EX}PZeroPos")),
        &p_feat,
        iri(&format!("{EX}F1")),
    ));
    quads.push(triple_q(
        iri(&format!("{EX}PZeroPos")),
        RDFS_LABEL,
        str_lit("zpos"),
    ));
    quads.push(triple_q(
        iri(&format!("{EX}PZeroNeg")),
        RDFS_LABEL,
        str_lit("zneg"),
    ));
    quads.push(triple_q(
        iri(&format!("{EX}PNaN")),
        RDFS_LABEL,
        str_lit("nan"),
    ));
    quads.push(triple_q(
        iri(&format!("{EX}PStr")),
        RDFS_LABEL,
        str_lit("str"),
    ));

    let (_dir, disk, mem) = seed_disk_and_mem(&quads);
    disk.checkpoint().unwrap();

    // 标准 BSBM_E5 形态（同时触发 DistinctSemi + DynRangeScan + Path D + DistinctTopK）
    let q_e5 = format!(
        "SELECT DISTINCT ?p ?label WHERE {{ \
            ?p <{RDFS_LABEL}> ?label . \
            FILTER (<{prod1}> != ?p) \
            <{prod1}> <{p_feat}> ?pf . \
            ?p <{p_feat}> ?pf . \
            <{prod1}> <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim < (?orig + 120) && ?sim > (?orig - 120)) \
        }} ORDER BY ?label ?p LIMIT 5"
    );
    let r_e5 = assert_ordered_eq(&disk, &q_e5, &["p", "label"]);
    assert_eq!(
        canon_rows_ordered(&r_e5, &["p", "label"]),
        canon_rows_ordered(&opt_exec_select(&mem, &q_e5), &["p", "label"])
    );
    assert!(!r_e5.is_empty());

    // 大客体锚点（> 64 行）拒推但结果必须等价
    let q_big_anchor = format!(
        "SELECT ?p ?sim WHERE {{ \
            ?a <{p_tag}> <{EX}Big> . \
            ?a <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim > ?orig && ?sim < (?orig + 20)) \
        }}"
    );
    assert_unordered_eq(&disk, &q_big_anchor);

    // 除零值错作 false（不崩溃）
    let q_div0 = format!(
        "SELECT ?p WHERE {{ \
            <{prod1}> <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim < (?orig / 0)) \
        }}"
    );
    assert!(opt_exec_select(&disk, &q_div0).is_empty());

    // NaN / -0.0 / +0.0 / 非数值边界
    let q_nan = format!(
        "SELECT ?p WHERE {{ \
            <{EX}PNaN> <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim >= ?orig) \
        }}"
    );
    assert_unordered_eq(&disk, &q_nan);
    let q_neg0 = format!(
        "SELECT ?p WHERE {{ \
            <{EX}PZeroNeg> <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim = ?orig) \
        }}"
    );
    assert_unordered_eq(&disk, &q_neg0);
    let q_str = format!(
        "SELECT ?p WHERE {{ \
            <{EX}PStr> <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim = ?orig) \
        }}"
    );
    assert_unordered_eq(&disk, &q_str);

    // ?s 冲突（左锚点与右扫描共享主语变量）
    let q_s_conflict = format!(
        "SELECT ?p ?sim WHERE {{ \
            ?p <{p_tag}> <{EX}Small> . \
            ?p <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim >= ?orig) \
        }}"
    );
    assert_unordered_eq(&disk, &q_s_conflict);

    // 未知函数静态错必须上抛
    let q_unknown = format!(
        "PREFIX ex: <{EX}> SELECT ?p WHERE {{ \
            <{prod1}> <{p_num1}> ?orig . \
            ?p <{p_num1}> ?sim . \
            FILTER (?sim < ex:unknownFn(?orig)) \
        }}"
    );
    let ast = parse_query(&q_unknown).unwrap();
    let alg = algebra::translate(&ast).unwrap();
    assert!(matches!(
        execute_algebra(&disk, &alg),
        Err(QueryError::UnknownFunction(_))
    ));
}
