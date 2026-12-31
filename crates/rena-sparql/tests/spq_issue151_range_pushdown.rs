//! Issue `#151` SPARQL 范围下推、可恢复 `'static` 游标、稳定 `OrderBy` Top-K、
//! 真实 `TermPat` `COUNT(*)`、`inline_dec_as_f64_exact` 双通道聚合、
//! `TrackedRows::transfer_to_retained` 与 `TrackingGraph` 提前 `NotFound` Phantom 集成锁。

use rena_rdf::inline_term::{
    encode_inline_decimal_scaled, encode_inline_i64, INLINE_INT_MAX_ID, INLINE_INT_MIN_ID,
    INLINE_SIGNED_MAX, INLINE_SIGNED_MIN,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use rena_sparql::algebra;
use rena_sparql::ast::{PredicatePat, SelectQuery, TermPat, TriplePat, TripleTermPat};
use rena_sparql::error::{ExprError, QueryError};
use rena_sparql::exec::guard::{
    set_query_guard, GlobalQueryMemoryPool, QueryGuard, QueryMemoryLease,
};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::service::ServiceExecutor;
use rena_sparql::exec::{
    execute_query, execute_query_with_config, execute_select, explain_plan, Bindings, ExecConfig,
    QueryResult,
};
use rena_sparql::parser::{parse_query, parse_select, parse_update};
use rena_sparql::update::execute_update_with_hook;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, StorageError, TenantId, WriteTx};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const XSD_BOOL: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DEC: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_DBL: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_DT: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
const XSD_STR: &str = "http://www.w3.org/2001/XMLSchema#string";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn lit(lex: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: Some(nn(dt)),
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

fn seed_both(quads: &[Quad]) -> (tempfile::TempDir, DiskDataset, MemoryDataset) {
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

fn run_rows(ds: &impl Dataset, q: &str) -> Vec<Bindings> {
    let ast = parse_query(q).unwrap();
    let alg = algebra::translate(&ast).unwrap();
    match execute_query(ds, &alg).unwrap() {
        QueryResult::Select(rows) => rows,
        _ => panic!("expected SELECT"),
    }
}

fn canonical_sorted(mut rows: Vec<Bindings>) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<Vec<(String, String)>> = rows
        .drain(..)
        .map(|b| {
            let mut pairs: Vec<(String, String)> =
                b.into_iter().map(|(k, v)| (k, format!("{v:?}"))).collect();
            pairs.sort();
            pairs
        })
        .collect();
    out.sort();
    out
}

fn canonical_ordered(rows: Vec<Bindings>) -> Vec<Vec<(String, String)>> {
    rows.into_iter()
        .map(|b| {
            let mut pairs: Vec<(String, String)> =
                b.into_iter().map(|(k, v)| (k, format!("{v:?}"))).collect();
            pairs.sort();
            pairs
        })
        .collect()
}

fn assert_parity_unordered(disk: &DiskDataset, mem: &MemoryDataset, q: &str) {
    let d_rows = run_rows(disk, q);
    let m_rows = run_rows(mem, q);
    assert_eq!(
        canonical_sorted(d_rows),
        canonical_sorted(m_rows),
        "unordered parity mismatch on query:\n{q}"
    );
}

#[test]
fn t10_section_214_parity_on_v7_disk_against_reference_filter() {
    let p = "urn:p:val";
    let mut quads = Vec::new();

    // 0xD 双精度极值、正负零缝隙边界、±2^-63、±1.0、+0.0
    let dbl_vals = [
        "-1.8446744073709549E19", // -(2^64 - 2^11)
        "-1.0E0",
        "-1.0842021724855044E-19", // -2^-63
        "0.0E0",
        "1.0842021724855044E-19", // +2^-63
        "1.0E0",
        "1.8446744073709549E19", // +(2^64 - 2^11)
        "NaN",                   // 词典回退 NaN，验证 != NaN
    ];
    for (i, lex) in dbl_vals.iter().enumerate() {
        quads.push(Quad::triple(
            iri(&format!("urn:d:{i}")),
            nn(p),
            lit(lex, XSD_DBL),
        ));
    }

    // 0xB 大整数 extremes & 2^58 浮点台阶
    let p_int = "urn:p:int";
    let ints = [
        INLINE_SIGNED_MIN,
        INLINE_SIGNED_MIN + 1,
        -100,
        0,
        1,
        (1i64 << 58) - 16,
        1i64 << 58,
        (1i64 << 58) + 32,
        INLINE_SIGNED_MAX - 1,
        INLINE_SIGNED_MAX,
    ];
    for (i, v) in ints.iter().enumerate() {
        assert!(encode_inline_i64(*v).is_some());
        quads.push(Quad::triple(
            iri(&format!("urn:i:{i}")),
            nn(p_int),
            lit(&v.to_string(), XSD_INT),
        ));
    }

    // 0xC 小数负非网格 & C_MAX 附近
    let p_dec = "urn:p:dec";
    let decs = [
        "-576460752303.423488", // C_MIN
        "-0.000002",
        "-0.000001",
        "0.0",
        "0.000001",
        "576460752303.423000",
        "576460752303.423487", // C_MAX
    ];
    for (i, d) in decs.iter().enumerate() {
        quads.push(Quad::triple(
            iri(&format!("urn:c:{i}")),
            nn(p_dec),
            lit(d, XSD_DEC),
        ));
    }
    assert!(encode_inline_decimal_scaled(INLINE_SIGNED_MAX).is_some());

    // 混合族：Bool + Int + String + DateTime (带偏移 + 无时区)
    let p_mix = "urn:p:mix";
    quads.push(Quad::triple(
        iri("urn:m:b1"),
        nn(p_mix),
        lit("true", XSD_BOOL),
    ));
    quads.push(Quad::triple(
        iri("urn:m:b0"),
        nn(p_mix),
        lit("false", XSD_BOOL),
    ));
    quads.push(Quad::triple(
        iri("urn:m:b_noncanon"),
        nn(p_mix),
        lit("1", XSD_BOOL),
    ));
    quads.push(Quad::triple(iri("urn:m:i2"), nn(p_mix), lit("7", XSD_INT)));
    quads.push(Quad::triple(iri("urn:m:str"), nn(p_mix), lit("2", XSD_STR)));
    quads.push(Quad::triple(
        iri("urn:m:dt_tz"),
        nn(p_mix),
        lit("2026-06-01T10:00:00+02:00", XSD_DT),
    ));
    quads.push(Quad::triple(
        iri("urn:m:dt_naive"),
        nn(p_mix),
        lit("2026-06-01T08:30:00", XSD_DT),
    ));

    let (_dir, disk, mem) = seed_both(&quads);

    // 验证物理计划确已融合为 IndexRangeScan
    let q_plan = "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?s ?o WHERE { ?s <urn:p:int> ?o . FILTER(?o >= -100 && ?o <= \"5.764607523034235E17\"^^xsd:double) }";
    let ast = parse_query(q_plan).unwrap();
    let alg = algebra::translate(&ast).unwrap();
    let plan = explain_plan(&disk, &alg, &ExecConfig::default()).unwrap();
    assert!(
        plan.contains("\"op\":\"IndexRangeScan\""),
        "plan should fuse IndexRangeScan: {plan}"
    );

    // D 族正负零缝隙 (-2^-64, +2^-64), ±2^64, prev(D_MIN), next(D_MAX), Int(1) 中心, != NaN
    let neg_gap = "-5.421010862427522E-20";
    let pos_gap = "5.421010862427522E-20";
    let dbl_queries = [
        format!("PREFIX xsd: <{XSD_STR:#}>\nSELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o < \"{neg_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o <= \"{neg_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o > \"{neg_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o >= \"{neg_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o = \"{neg_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o < \"{pos_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o > \"{pos_gap}\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o >= \"1.8446744073709552E19\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o < \"1.8446744073709552E19\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o <= \"-1.8446744073709552E19\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o < \"-1.8446744073709549E19\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o > \"1.8446744073709549E19\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o = \"1\"^^<http://www.w3.org/2001/XMLSchema#integer>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p}> ?o . FILTER(?o != \"NaN\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
    ];
    for q in &dbl_queries {
        assert_parity_unordered(&disk, &mem, q);
    }

    // Blocker-2: 0xB vs Double 61 轮 (576460752303423500 <= 命中 I_MAX) & 2^58 平台 & 一元负号
    let int_queries = [
        format!("SELECT ?s ?o WHERE {{ ?s <{p_int}> ?o . FILTER(?o <= \"5.764607523034235E17\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_int}> ?o . FILTER(?o < \"5.764607523034235E17\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_int}> ?o . FILTER(?o = \"2.8823037615171174E17\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_int}> ?o . FILTER(?o >= -100 && ?o <= -50) }}"),
    ];
    for q in &int_queries {
        assert_parity_unordered(&disk, &mem, q);
    }
    const { assert!(INLINE_INT_MIN_ID < INLINE_INT_MAX_ID) };
    let max_hit = run_rows(&disk, &int_queries[0]);
    assert_eq!(
        max_hit.len(),
        ints.len(),
        "Blocker-2 <= 576460752303423500 须包含 I_MAX"
    );

    // C 族：负非网格 floor、Cmax 前邻浮点尾部 Shell 检查
    let dec_queries = [
        format!("SELECT ?s ?o WHERE {{ ?s <{p_dec}> ?o . FILTER(?o <= \"-0.0000012\"^^<http://www.w3.org/2001/XMLSchema#decimal>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_dec}> ?o . FILTER(?o > \"-0.0000012\"^^<http://www.w3.org/2001/XMLSchema#decimal>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_dec}> ?o . FILTER(?o <= \"576460752303.4234\"^^<http://www.w3.org/2001/XMLSchema#double>) }}"),
    ];
    for q in &dec_queries {
        assert_parity_unordered(&disk, &mem, q);
    }

    // 混合族："1"^^xsd:boolean 回退、+02:00 vs naive dateTime、"2" > 10 && "2" < 5 跨族 cmp_terms 回落
    let mix_queries = [
        format!("SELECT ?s ?o WHERE {{ ?s <{p_mix}> ?o . FILTER(?o = \"1\"^^<http://www.w3.org/2001/XMLSchema#boolean>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_mix}> ?o . FILTER(?o = true) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_mix}> ?o . FILTER(?o >= \"2026-06-01T08:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime> && ?o <= \"2026-06-01T09:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime>) }}"),
        format!("SELECT ?s ?o WHERE {{ ?s <{p_mix}> ?o . FILTER(?o > 5 && ?o < 10) }}"),
    ];
    for q in &mix_queries {
        assert_parity_unordered(&disk, &mem, q);
    }

    // SERVICE 序列化支持 IndexRangeScan 回写为 FILTER(...)
    struct CaptureSvc(std::sync::Mutex<Vec<String>>);
    impl ServiceExecutor for CaptureSvc {
        fn execute(&self, _endpoint: &str, query: &str) -> Result<Vec<Bindings>, ExprError> {
            self.0.lock().unwrap().push(query.to_string());
            let mut b = Bindings::new();
            b.insert("s".into(), iri("urn:i:0"));
            b.insert("o".into(), lit("1", XSD_INT));
            Ok(vec![b])
        }
    }
    let cap_svc = Arc::new(CaptureSvc(std::sync::Mutex::new(Vec::new())));
    let ast_svc = parse_query("SELECT ?s ?o WHERE { SERVICE <http://remote.test/ep> { ?s <urn:p:int> ?o . FILTER(?o >= 0) } }").unwrap();
    let alg_svc = algebra::translate(&ast_svc).unwrap();
    let cfg_svc = ExecConfig {
        service_executor: Some(cap_svc.clone()),
        ..ExecConfig::default()
    };
    let svc_res = execute_query_with_config(&disk, &alg_svc, &cfg_svc).unwrap();
    let QueryResult::Select(svc_rows) = svc_res else {
        panic!("expected Select");
    };
    assert_eq!(svc_rows.len(), 1);
    let sent = cap_svc.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("FILTER("),
        "IndexRangeScan 经 SERVICE 序列化应重发 FILTER(...): {}",
        sent[0]
    );
}

#[test]
fn t11_safety_predicates_undef_group_count_star_and_legacy_triple_term_fix() {
    let tt_valid = Term::Triple(Arc::new(TripleTerm::new(
        iri("urn:ts"),
        nn("urn:tp"),
        Term::Literal(Literal {
            lexical: "lit".into(),
            datatype: Some(nn(XSD_STR)),
            lang: None,
            dir: None,
        }),
    )));
    let tt_other = Term::Triple(Arc::new(TripleTerm::new(
        iri("urn:ts"),
        nn("urn:tp"),
        iri("urn:to"),
    )));
    let quads = vec![
        Quad::triple(iri("urn:r1"), nn("urn:p"), lit("1", XSD_INT)),
        Quad::triple(iri("urn:x"), nn("urn:same"), iri("urn:y")),
        Quad::triple(iri("urn:tt:s1"), nn("urn:tt:p"), tt_valid),
        Quad::triple(iri("urn:tt:s2"), nn("urn:tt:p"), tt_other),
    ];
    let (_dir, disk, mem) = seed_both(&quads);

    // LeftJoin.expr EXISTS unknownFn 静态错必须传播，不可被外层 FILTER(?x > 10) 短路吞没
    let q_lj_err = "SELECT ?x ?y WHERE { VALUES ?x { 0 } OPTIONAL { VALUES ?y { 1 } FILTER EXISTS { ?a <urn:p> ?b . FILTER(UNKNOWN_FN(?a)) } } FILTER(?x > 10) }";
    let ast_lj = parse_query(q_lj_err).unwrap();
    let alg_lj = algebra::translate(&ast_lj).unwrap();
    assert!(
        matches!(
            execute_query(&disk, &alg_lj),
            Err(QueryError::UnknownFunction(_))
        ),
        "LeftJoin.expr EXISTS 静态错不可被空左短路吞没"
    );

    // VALUES ?g { UNDEF } GROUP BY ?g
    assert_parity_unordered(
        &disk,
        &mem,
        "SELECT ?g WHERE { VALUES ?g { UNDEF } FILTER(!BOUND(?g)) } GROUP BY ?g",
    );

    // COUNT(*) 含变量 TripleTerm <<(?a <urn:p> ?b)>> -> 0
    assert_parity_unordered(
        &disk,
        &mem,
        "SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:tt:p> <<( ?a <urn:tp> ?b )>> }",
    );
    // ?x <urn:same> ?x -> 0
    assert_parity_unordered(
        &disk,
        &mem,
        "SELECT (COUNT(*) AS ?c) WHERE { ?x <urn:same> ?x }",
    );

    // Concern-1: legacy.rs:80, 119 精确回归
    let q_ok = parse_select(
        "SELECT ?s WHERE { ?s <urn:tt:p> <<( <urn:ts> <urn:tp> \"lit\"^^<http://www.w3.org/2001/XMLSchema#string> )>> }",
    )
    .unwrap();
    let leg_rows = execute_select(&disk, &q_ok).unwrap();
    assert_eq!(
        leg_rows.len(),
        1,
        "legacy.rs 须放行含字面量客体的 TripleTerm"
    );

    let q_bad_obj = SelectQuery {
        projection: vec!["s".to_string()],
        bgp: vec![TriplePat {
            s: TermPat::Var("s".to_string()),
            p: PredicatePat::Iri("urn:tt:p".to_string()),
            o: TermPat::TripleTerm(Box::new(TripleTermPat {
                s: TermPat::Literal("bad".to_string(), None, None, None),
                p: TermPat::Iri("urn:tp".to_string()),
                o: TermPat::Iri("urn:to".to_string()),
            })),
        }],
    };
    let bad_obj_rows = execute_select(&disk, &q_bad_obj).unwrap();
    assert!(
        bad_obj_rows.is_empty(),
        "legacy.rs 须拒绝客体位字面量主语的 TripleTerm"
    );

    let q_bad_subj = SelectQuery {
        projection: vec!["o".to_string()],
        bgp: vec![TriplePat {
            s: TermPat::TripleTerm(Box::new(TripleTermPat {
                s: TermPat::Literal("bad".to_string(), None, None, None),
                p: TermPat::Iri("urn:tp".to_string()),
                o: TermPat::Iri("urn:to".to_string()),
            })),
            p: PredicatePat::Iri("urn:tt:p".to_string()),
            o: TermPat::Var("o".to_string()),
        }],
    };
    let bad_subj_rows = execute_select(&disk, &q_bad_subj).unwrap();
    assert!(
        bad_subj_rows.is_empty(),
        "legacy.rs 须拒绝主语位字面量主语的 TripleTerm"
    );
}

#[test]
fn t12_orderby_topk_multi_subject_int_dec_merge_and_offset_budget() {
    let p_num = "urn:order:num";
    let p_mix_num = "urn:order:intdec";
    let p_bad_mix = "urn:order:badmix";
    let quads = vec![
        // 同值 100 多主语 + 多值
        Quad::triple(iri("urn:s1"), nn(p_num), lit("100", XSD_INT)),
        Quad::triple(iri("urn:s2"), nn(p_num), lit("100", XSD_INT)),
        Quad::triple(iri("urn:s3"), nn(p_num), lit("100", XSD_INT)),
        Quad::triple(iri("urn:s4"), nn(p_num), lit("50", XSD_INT)),
        Quad::triple(iri("urn:s5"), nn(p_num), lit("10", XSD_INT)),
        // {0xB, 0xC} 混排
        Quad::triple(iri("urn:m1"), nn(p_mix_num), lit("10", XSD_INT)),
        Quad::triple(iri("urn:m2"), nn(p_mix_num), lit("2.5", XSD_DEC)),
        Quad::triple(iri("urn:m3"), nn(p_mix_num), lit("15", XSD_INT)),
        Quad::triple(iri("urn:m4"), nn(p_mix_num), lit("12.25", XSD_DEC)),
        // {0xA, 0xB} 混排（inline_order_whitelist 拒 -> 回退排序）
        Quad::triple(iri("urn:x1"), nn(p_bad_mix), lit("true", XSD_BOOL)),
        Quad::triple(iri("urn:x2"), nn(p_bad_mix), lit("5", XSD_INT)),
        Quad::triple(iri("urn:x3"), nn(p_bad_mix), lit("false", XSD_BOOL)),
    ];
    let (_dir, disk, mem) = seed_both(&quads);

    // 多主语 (s1/s2/s3, p, 100) DESC LIMIT 2：必须保留所有 ?s 绑定与 100 多重集
    let q_topk = "SELECT ?s ?o WHERE { ?s <urn:order:num> ?o } ORDER BY DESC(?o) LIMIT 2";
    let d_topk = run_rows(&disk, q_topk);
    assert_eq!(d_topk.len(), 2);
    for row in &d_topk {
        assert_eq!(row.get("o"), Some(&lit("100", XSD_INT)));
        assert!(row.get("s").is_some());
    }
    let m_topk = run_rows(&mem, q_topk);
    assert_eq!(d_topk.len(), m_topk.len());

    // {0xB, 0xC} ASC & DESC
    for q in [
        "SELECT ?s ?o WHERE { ?s <urn:order:intdec> ?o } ORDER BY ASC(?o) LIMIT 3",
        "SELECT ?s ?o WHERE { ?s <urn:order:intdec> ?o } ORDER BY DESC(?o) LIMIT 3",
        "SELECT ?s ?o WHERE { ?s <urn:order:intdec> ?o } ORDER BY ASC(?o)",
        "SELECT ?s ?o WHERE { ?s <urn:order:badmix> ?o } ORDER BY DESC(?o) LIMIT 2",
    ] {
        assert_eq!(
            canonical_ordered(run_rows(&disk, q)),
            canonical_ordered(run_rows(&mem, q)),
            "ordered parity failed on {q}"
        );
    }

    // OFFSET 100 LIMIT 5 配 max_records = 10 -> 必须触发 ResourceLimit
    let dir2 = tempfile::tempdir().unwrap();
    let big_disk = DiskDataset::open(dir2.path(), 0).unwrap();
    {
        let mut tx = big_disk.begin_write().unwrap();
        for i in 0..120i64 {
            tx.insert(&Quad::triple(
                iri(&format!("urn:big:{i}")),
                nn("urn:big:p"),
                lit(&i.to_string(), XSD_INT),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let _g = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(30),
        timeout_ms: 30_000,
        cancel: None,
        max_records: 10,
        memory_lease: None,
    });
    let ast_off = parse_query(
        "SELECT ?s ?o WHERE { ?s <urn:big:p> ?o } ORDER BY DESC(?o) OFFSET 100 LIMIT 5",
    )
    .unwrap();
    let alg_off = algebra::translate(&ast_off).unwrap();
    let err = execute_query(&big_disk, &alg_off).unwrap_err();
    assert!(
        matches!(err, QueryError::ResourceLimit(_)),
        "OFFSET 100 under max_records=10 must return ResourceLimit, got {err:?}"
    );
}

#[test]
fn t11_resumable_static_cursors_across_join_leftjoin_joinunion_and_lang() {
    let mut quads = Vec::new();
    for i in 0..25u32 {
        quads.push(Quad::triple(
            iri("urn:hub"),
            nn("urn:item"),
            iri(&format!("urn:v:{i:02}")),
        ));
        quads.push(Quad::triple(
            iri(&format!("urn:v:{i:02}")),
            nn("urn:tag"),
            lang_lit("hello", "en"),
        ));
    }
    quads.push(Quad::triple(iri("urn:l1"), nn("urn:l"), iri("urn:hub")));
    quads.push(Quad::triple(iri("urn:l2"), nn("urn:l"), iri("urn:miss")));
    quads.push(Quad::triple(
        iri("urn:u1"),
        nn("urn:branchA"),
        iri("urn:v:01"),
    ));
    quads.push(Quad::triple(
        iri("urn:u2"),
        nn("urn:branchB"),
        iri("urn:v:02"),
    ));

    let (_dir, disk, mem) = seed_both(&quads);

    // 10 -> 20 恢复游标：Join + LeftJoin + JoinUnion + @lang 回退
    for q in [
        "SELECT ?x ?v WHERE { ?x <urn:l> ?h . ?h <urn:item> ?v } LIMIT 10",
        "SELECT ?x ?v WHERE { ?x <urn:l> ?h . ?h <urn:item> ?v } LIMIT 20",
        "SELECT ?x ?h ?v WHERE { ?x <urn:l> ?h . OPTIONAL { ?h <urn:item> ?v } } LIMIT 15",
        "SELECT ?x ?v WHERE { ?x <urn:l> ?h . ?h <urn:item> ?v . ?v <urn:tag> \"hello\"@EN } LIMIT 12",
        "SELECT ?x ?v WHERE { { ?x <urn:branchA> ?v } UNION { ?x <urn:branchB> ?v } } LIMIT 2",
    ] {
        let d_rows = run_rows(&disk, q);
        let m_rows = run_rows(&mem, q);
        assert_eq!(d_rows.len(), m_rows.len(), "row count mismatch on {q}");
        let d_set: HashSet<_> = canonical_sorted(d_rows).into_iter().collect();
        let m_set: HashSet<_> = canonical_sorted(m_rows).into_iter().collect();
        assert_eq!(d_set, m_set, "cursor result mismatch on {q}");
    }
}

#[test]
fn t13_dual_accum_group_bit_exact_mixed_double_and_memory_transfer() {
    // V7-F02 + V4-M03: 同 v7 视图逐比特 f64::to_bits() 对拍 + {0xB, 0xC} 精确 + MIN/MAX
    let p_mix = "urn:agg:mix";
    let p_exact = "urn:agg:exact";
    let p_mm = "urn:agg:minmax";
    let quads = vec![
        Quad::triple(iri("urn:a:1"), nn(p_mix), lit("500000000001.1", XSD_DEC)),
        Quad::triple(iri("urn:a:2"), nn(p_mix), lit("500000000001.7", XSD_DEC)),
        Quad::triple(iri("urn:a:3"), nn(p_mix), lit("576460752301.3", XSD_DEC)),
        Quad::triple(iri("urn:a:4"), nn(p_mix), lit("100000000001.001", XSD_DEC)),
        Quad::triple(iri("urn:a:5"), nn(p_mix), lit("0.0E0", XSD_DBL)),
        Quad::triple(iri("urn:e:1"), nn(p_exact), lit("0.000001", XSD_DEC)),
        Quad::triple(iri("urn:e:2"), nn(p_exact), lit("0.000039", XSD_DEC)),
        Quad::triple(iri("urn:e:3"), nn(p_exact), lit("10", XSD_INT)),
        Quad::triple(iri("urn:mm:1"), nn(p_mm), lit("5", XSD_INT)),
        Quad::triple(iri("urn:mm:2"), nn(p_mm), lit("5.0", XSD_DEC)),
        Quad::triple(iri("urn:mm:3"), nn(p_mm), lit("20", XSD_INT)),
    ];
    let (_dir, disk, mem) = seed_both(&quads);

    // 同 v7 快照用 IF(true, ?o, ?o) 禁用快路径作为逐比特黄金基准
    let q_fast =
        "SELECT (SUM(?o) AS ?s) (AVG(?o) AS ?a) (COUNT(?o) AS ?c) WHERE { ?x <urn:agg:mix> ?o }";
    let q_base = "SELECT (SUM(IF(true, ?o, ?o)) AS ?s) (AVG(IF(true, ?o, ?o)) AS ?a) (COUNT(?o) AS ?c) WHERE { ?x <urn:agg:mix> ?o }";
    let r_fast = run_rows(&disk, q_fast);
    let r_base = run_rows(&disk, q_base);
    assert_eq!(r_fast.len(), 1);
    assert_eq!(r_base.len(), 1);
    let get_f64_bits = |b: &Bindings, var: &str| -> u64 {
        match b.get(var) {
            Some(Term::Literal(l)) => l.lexical.parse::<f64>().unwrap().to_bits(),
            other => panic!("expected literal {var}, got {other:?}"),
        }
    };
    assert_eq!(
        get_f64_bits(&r_fast[0], "s"),
        get_f64_bits(&r_base[0], "s"),
        "mixed Double SUM f64::to_bits() 须与同 v7 基准完全一致"
    );
    assert_eq!(
        get_f64_bits(&r_fast[0], "a"),
        get_f64_bits(&r_base[0], "a"),
        "mixed Double AVG f64::to_bits() 须与同 v7 基准完全一致"
    );

    assert_parity_unordered(
        &disk,
        &mem,
        "SELECT (SUM(?o) AS ?s) (AVG(?o) AS ?a) (COUNT(?o) AS ?c) WHERE { ?x <urn:agg:exact> ?o }",
    );
    assert_parity_unordered(
        &disk,
        &mem,
        "SELECT (MIN(?o) AS ?mn) (MAX(?o) AS ?mx) WHERE { ?x <urn:agg:minmax> ?o }",
    );
    assert_parity_unordered(
        &disk,
        &mem,
        "SELECT (MIN(?o) AS ?mn) (MAX(?o) AS ?mx) WHERE { ?x <urn:agg:minmax> ?o . FILTER(?o >= 6 && ?o <= 20) }",
    );

    // Blocker-1: 1 MiB 池下 OrderBy(Group) 与 800 KiB 净留存单步 transfer_to_retained 不误报 503
    let dir_pool = tempfile::tempdir().unwrap();
    let pool_disk = DiskDataset::open(dir_pool.path(), 0).unwrap();
    {
        let mut tx = pool_disk.begin_write().unwrap();
        // ~1000 个较大组，最终留存约 ~700 KiB（> 550 KiB 且 < 1 MiB，若 2x 峰值 ~1.4 MiB 将误报 503）
        let pad = "p".repeat(450);
        for i in 0..1000u32 {
            tx.insert(&Quad::triple(
                iri(&format!("urn:g:{i:04}:{pad}")),
                nn("urn:gp:k"),
                lit(&(i as i64).to_string(), XSD_INT),
            ))
            .unwrap();
        }
        // 另有 200 行 Join(Group1, Group2) 嵌套测试谓语
        for i in 0..200u32 {
            let s = iri(&format!("urn:jg:{i:04}"));
            tx.insert(&Quad::triple(
                s.clone(),
                nn("urn:gp:a"),
                lit(&(i as i64).to_string(), XSD_INT),
            ))
            .unwrap();
            tx.insert(&Quad::triple(
                s,
                nn("urn:gp:b"),
                lit(&(i as i64 * 2).to_string(), XSD_INT),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let pool = Arc::new(GlobalQueryMemoryPool::new(1024 * 1024));
    let lease: Option<Arc<QueryMemoryLease>> = pool.try_acquire_lease().unwrap();
    {
        let _g = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(30),
            timeout_ms: 30_000,
            cancel: None,
            max_records: 1_000_000,
            memory_lease: lease.clone(),
        });
        let q =
            "SELECT ?s (SUM(?o) AS ?sm) WHERE { ?s <urn:gp:k> ?o } GROUP BY ?s ORDER BY DESC(?sm)";
        let ast = parse_query(q).unwrap();
        let alg = algebra::translate(&ast).unwrap();
        let res = execute_query_with_config(&pool_disk, &alg, &ExecConfig::default())
            .expect("transfer_to_retained 单步迁移不应触发 2x 假性 GlobalMemoryExhausted");
        let QueryResult::Select(rows) = res else {
            panic!("expected Select");
        };
        assert_eq!(rows.len(), 1000);
        assert!(
            pool.used_bytes() >= 550 * 1024 && pool.used_bytes() <= pool.limit_bytes(),
            "保留字节须 >= 550 KiB 且 <= 1 MiB 池上限: used={}",
            pool.used_bytes()
        );

        // Join(Group1, Group2) 嵌套保留验证
        let q_join_grp = "SELECT ?s ?sa ?sb WHERE { { SELECT ?s (SUM(?a) AS ?sa) WHERE { ?s <urn:gp:a> ?a } GROUP BY ?s } { SELECT ?s (SUM(?b) AS ?sb) WHERE { ?s <urn:gp:b> ?b } GROUP BY ?s } }";
        let ast_jg = parse_query(q_join_grp).unwrap();
        let alg_jg = algebra::translate(&ast_jg).unwrap();
        let res_jg =
            execute_query_with_config(&pool_disk, &alg_jg, &ExecConfig::default()).unwrap();
        let QueryResult::Select(rows_jg) = res_jg else {
            panic!("expected Select");
        };
        assert_eq!(rows_jg.len(), 200);
        assert!(pool.used_bytes() <= pool.limit_bytes());
    }
    drop(lease);
    assert_eq!(pool.used_bytes(), 0, "租约 Drop 后全局池须精确归零");
}

#[test]
fn t09_t14_tracking_graph_early_notfound_phantom_and_write_outcome_uncertain() {
    // 1. StorageError::WriteOutcomeUncertain -> QueryError::WriteOutcomeUncertain
    let mapped =
        QueryError::from_storage(StorageError::WriteOutcomeUncertain("raft timeout".into()));
    assert!(matches!(mapped, QueryError::WriteOutcomeUncertain(_)));

    // 2. TrackingGraph 在 predicate NotFound 提前返回 Empty 时仍须捕获并发写入 Phantom
    struct OlderReadFirstDisk {
        disk: DiskDataset,
        stale_graph: RefCell<Option<<DiskDataset as Dataset>::G>>,
    }

    impl Dataset for OlderReadFirstDisk {
        type G = <DiskDataset as Dataset>::G;
        type Tx = <DiskDataset as Dataset>::Tx;

        fn tenant(&self) -> TenantId {
            self.disk.tenant()
        }

        fn default_graph(&self) -> Result<Self::G, StorageError> {
            if let Some(old) = self.stale_graph.borrow_mut().take() {
                return Ok(old);
            }
            self.disk.default_graph()
        }

        fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
            self.disk.begin_write()
        }

        fn committed_version(&self) -> Option<u64> {
            self.disk.committed_version()
        }

        fn supports_staged_read_validation(&self) -> bool {
            self.disk.supports_staged_read_validation()
        }

        fn staging_version(&self) -> Option<u64> {
            self.disk.staging_version()
        }

        fn has_write_conflict_since(
            &self,
            since_txid: u64,
            read_set: &rena_storage::ReadPatternSet,
        ) -> bool {
            self.disk.has_write_conflict_since(since_txid, read_set)
        }

        fn tx_base_graph(&self, tx: &Self::Tx) -> Option<Self::G> {
            self.disk.tx_base_graph(tx)
        }

        fn prepare_write_batch(
            &self,
            target: rena_storage::GraphTarget,
            deletes: &[Quad],
            inserts: &[Quad],
        ) -> Result<rena_storage::PreparedWriteBatch, StorageError> {
            self.disk.prepare_write_batch(target, deletes, inserts)
        }

        fn is_write_gate_busy(&self) -> bool {
            self.disk.is_write_gate_busy()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 0).unwrap();
    {
        let mut tx = disk.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("urn:seed"),
            nn("urn:seed_p"),
            lit("1", XSD_INT),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let old_snap = disk.default_graph().unwrap();
    // 并发提交 <urn:phantom_p>（old_snap 词典里完全不存在此谓语 → resolve_graph_pred_ids NotFound）
    {
        let mut tx = disk.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("urn:ph"),
            nn("urn:phantom_p"),
            lit("42", XSD_INT),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let wrapper = OlderReadFirstDisk {
        disk,
        stale_graph: RefCell::new(Some(old_snap)),
    };
    let upd = parse_update(
        "DELETE { ?s <urn:phantom_p> ?o } INSERT { ?s <urn:phantom_done> ?o . <urn:marker> <urn:saw> ?v } WHERE { <urn:seed> <urn:seed_p> ?v . OPTIONAL { ?s <urn:phantom_p> ?o . FILTER(?o > 10) } }",
    )
    .unwrap();
    let mut del_seen = Vec::new();
    execute_update_with_hook(&wrapper, &upd, &mut |_, del, _| {
        del_seen.extend_from_slice(del);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        del_seen.len(),
        1,
        "NotFound 提前返回仍须命中 Phantom 并重物化删除"
    );
    let rows = run_rows(
        &wrapper.disk,
        "SELECT ?o WHERE { ?s <urn:phantom_done> ?o }",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("o"), Some(&lit("42", XSD_INT)));
}
