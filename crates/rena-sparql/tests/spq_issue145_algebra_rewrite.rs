//! Issue `#145`: SPARQL 通用代数等价重写规则库与 `SemiJoin`/`AntiJoin` 全链路回归及负控测试套件。
//!
//! Coverage:
//! - `T-10` / `RENA-QUERY-I145-05`: `precheck_unknown_functions` 双入口前置（死支 `UnknownFunction` 必报）；
//! - `T-01..T-09`: `FILTER`/`VALUES` 分发、`sameTerm`/`=` 双轨等值、恒等化简与 CSE、子查询与 `EXISTS` 去关联及负控、三路径流式与同步 `SemiJoin`/`AntiJoin`。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self, Expr, GraphName, GraphPattern, TriplePattern, Variable};
use rena_sparql::ast::{PredicatePat, TermPat};
use rena_sparql::error::QueryError;
use rena_sparql::exec::{
    execute_algebra, execute_query, execute_query_with_config, explain_plan, Bindings, ExecConfig,
    QueryResult,
};
use rena_sparql::optimize::Optimizer;
use rena_sparql::parse_query;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn sorted_rows(mut rows: Vec<Bindings>) -> Vec<Vec<(String, Term)>> {
    let mut out: Vec<Vec<(String, Term)>> = rows
        .drain(..)
        .map(|row| {
            let mut kv: Vec<(String, Term)> = row.into_iter().collect();
            kv.sort_by(|a, b| a.0.cmp(&b.0));
            kv
        })
        .collect();
    out.sort();
    out
}

fn assert_query_parity(ds: &MemoryDataset, sparql: &str) -> Vec<Vec<(String, Term)>> {
    let q = parse_query(sparql).expect("parse query");
    let alg = algebra::translate(&q).expect("translate");
    let g = ds.default_graph().expect("default graph");
    let named: Vec<NamedNode> = g.named_graphs().collect();
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen = std::cell::Cell::new(0u64);
    let ctx = rena_sparql::exec::physical::ExecCtx {
        graph: &g,
        named_graphs: &named,
        service_executor: None,
        union_default: false,
        now_lexical: "2026-12-15T00:00:00Z".into(),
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
    let expected =
        sorted_rows(rena_sparql::exec::physical::execute(&raw_op, &ctx).expect("raw exec"));
    let actual = sorted_rows(execute_algebra(ds, &alg).expect("optimized exec"));
    assert_eq!(actual, expected, "parity mismatch for query:\n{sparql}");

    let cfg = ExecConfig::default();
    if let Ok(QueryResult::Select(sel)) = execute_query_with_config(ds, &alg, &cfg) {
        assert_eq!(
            sorted_rows(sel),
            expected,
            "select stream parity mismatch:\n{sparql}"
        );
    }
    expected
}

#[test]
fn t003_unknown_function_survives_pruned_branches_on_both_execute_and_explain() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            s: iri("http://e/s1"),
            p: NamedNode::new("http://e/p"),
            o: iri("http://e/o1"),
            g: None,
        })
        .unwrap();
        tx.commit().unwrap();
    }

    // 死支场景 1: 空 VALUES 旁含未知扩展函数
    let q_empty_values = "PREFIX : <http://e/> PREFIX ex: <http://ex/> SELECT ?s WHERE { VALUES ?x {} ?s :p ?o . FILTER(ex:noSuchFn(?o)) }";
    let alg1 = algebra::translate(&parse_query(q_empty_values).unwrap()).unwrap();
    let exec_err = execute_query(&ds, &alg1).unwrap_err();
    assert!(
        matches!(exec_err, QueryError::UnknownFunction(_)),
        "expected UnknownFunction on execute_query, got {exec_err:?}"
    );
    let exp_err = explain_plan(&ds, &alg1, &ExecConfig::default()).unwrap_err();
    assert!(
        matches!(exp_err, QueryError::UnknownFunction(_)),
        "expected UnknownFunction on explain_plan, got {exp_err:?}"
    );

    // 死支场景 2: UNION 其中一支含不可能满足的 null-rejecting 过滤且另一侧或本支含未知扩展函数
    let q_dead_union = "PREFIX : <http://e/> PREFIX ex: <http://ex/> SELECT ?s WHERE { { ?s :p ?o } UNION { ?s :p ?o . FILTER(ex:missingFn(?s)) } FILTER(BOUND(?onlyInFirst) && ?onlyInFirst = :v) }";
    let alg2 = algebra::translate(&parse_query(q_dead_union).unwrap()).unwrap();
    assert!(matches!(
        execute_query(&ds, &alg2),
        Err(QueryError::UnknownFunction(_))
    ));
    assert!(matches!(
        explain_plan(&ds, &alg2, &ExecConfig::default()),
        Err(QueryError::UnknownFunction(_))
    ));

    // 正例确认辅助工具函数工作正常
    assert_query_parity(&ds, "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?o }");
    let _ = Optimizer { estimator: None };
}

#[test]
fn t004_10k_deep_chain_optimize_no_stack_overflow() {
    let mut pat = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/p".into()),
        o: TermPat::Var("o".into()),
    }]);
    for i in 0..10_000usize {
        pat = GraphPattern::Extend {
            inner: Box::new(pat),
            var: Variable(format!("x{i}")),
            expr: Expr::Term(iri("http://e/c")),
        };
    }
    let opt = Optimizer { estimator: None };
    let out = opt.optimize_in(pat, &GraphName::Default);
    assert!(matches!(out, GraphPattern::Extend { .. }));
}

fn lit_int(n: &str) -> Term {
    Term::Literal(rena_rdf::term::Literal {
        lexical: n.into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn lit_dec(n: &str) -> Term {
    Term::Literal(rena_rdf::term::Literal {
        lexical: n.into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#decimal")),
        lang: None,
        dir: None,
    })
}

fn lit_lang(s: &str, l: &str) -> Term {
    Term::Literal(rena_rdf::term::Literal {
        lexical: s.into(),
        datatype: None,
        lang: Some(l.into()),
        dir: None,
    })
}

fn opt_str(sparql: &str) -> String {
    let alg = algebra::translate(&parse_query(sparql).unwrap()).unwrap();
    let opt = Optimizer { estimator: None };
    let out = opt.optimize_in(alg.pattern, &GraphName::Default);
    format!("{out:?}")
}

#[test]
fn t006_filter_distribution_leftjoin_reduction_and_negative_controls() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for (s, p, o) in [
            (iri("http://e/s1"), "http://e/a", lit_int("1")),
            (iri("http://e/s1"), "http://e/c", lit_int("10")),
            (iri("http://e/s1"), "http://e/l", lit_lang("hi", "EN")),
            (iri("http://e/s1"), "http://e/r", iri("http://e/rv")),
            (iri("http://e/s2"), "http://e/a", lit_int("99")),
            (iri("http://e/s2"), "http://e/l", lit_lang("hi", "en")),
            (iri("http://e/s2"), "http://e/b", lit_int("2")),
            (iri("http://e/s2"), "http://e/other", iri("http://e/ov")),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g: None,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. 正例: null-rejecting Filter on R-only var ?r reduces LeftJoin -> Join in plan JSON
    let q_lj_reduce = "PREFIX : <http://e/> SELECT ?s ?r WHERE { ?s :a ?a . OPTIONAL { ?s :r ?r } FILTER(?r = :rv) }";
    let res_lj = assert_query_parity(&ds, q_lj_reduce);
    assert_eq!(res_lj.len(), 1);
    let alg_lj = algebra::translate(&parse_query(q_lj_reduce).unwrap()).unwrap();
    let json_lj = explain_plan(&ds, &alg_lj, &ExecConfig::default()).unwrap();
    assert!(
        !json_lj.contains("\"LeftJoin\""),
        "expected LeftJoin -> Join reduction, plan={json_lj}"
    );

    // 2. B3 反例: 1 IN (?r, 1) 与 !((?a = 1) && (?r = 2)) 与 COALESCE(?r, 1) = 1 绝不可归约 LeftJoin
    for q in [
        "PREFIX : <http://e/> SELECT ?s ?r WHERE { ?s :a ?a . OPTIONAL { ?s :r ?r } FILTER(1 IN (?r, 1)) }",
        "PREFIX : <http://e/> SELECT ?s ?r WHERE { ?s :a ?a . OPTIONAL { ?s :r ?r } FILTER(!((?a = 1) && (?r = 2))) }",
        "PREFIX : <http://e/> SELECT ?s ?r WHERE { ?s :a ?a . OPTIONAL { ?s :r ?r } FILTER(COALESCE(?r, 1) = 1) }",
    ] {
        let rows = assert_query_parity(&ds, q);
        assert!(
            !rows.is_empty(),
            "expected unmatched LHS rows to survive: {q}"
        );
        let dbg = opt_str(q);
        assert!(
            dbg.contains("LeftJoin"),
            "must NOT reduce LeftJoin for {q}, got {dbg}"
        );
    }

    // 3. B1 反例: ?x 在 LeftJoin 左支可选且右支出现 -> Filter(?x = 10) 绝不可推入左支
    let q_shared_opt = "PREFIX : <http://e/> SELECT ?s ?x WHERE { ?s :a ?a . OPTIONAL { ?s :b ?x } OPTIONAL { ?s :c ?x } FILTER(?x = 10) }";
    let rows_shared = assert_query_parity(&ds, q_shared_opt);
    assert_eq!(rows_shared.len(), 1, "s1 matches :c 10 via second OPTIONAL");

    // 4. B2 反例: 空 group_vars HAVING(1=2) 与 Group @lang 大小写敏感
    let q_empty_having =
        "PREFIX : <http://e/> SELECT (COUNT(*) AS ?c) WHERE { ?s :a 777 } HAVING(1 = 2)";
    assert!(
        assert_query_parity(&ds, q_empty_having).is_empty(),
        "empty group_vars HAVING(1=2) must return 0 rows, not 1 row with COUNT=0"
    );
    let q_lang_having = "PREFIX : <http://e/> SELECT ?l (COUNT(*) AS ?c) WHERE { ?s :l ?l } GROUP BY ?l HAVING(REGEX(LANG(?l), \"^EN$\"))";
    assert_query_parity(&ds, q_lang_having);

    // 5. B2/Slice 阻隔与 RAND() 禁跨 Union 复制
    let q_slice = "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { ?s :a ?a } LIMIT 1 } FILTER(?a = 999) }";
    assert_query_parity(&ds, q_slice);
    let q_rand_union = "PREFIX : <http://e/> SELECT ?s WHERE { { ?s :a ?a } UNION { ?s :b ?b } FILTER(RAND() >= 0.0) }";
    let alg_ru = algebra::translate(&parse_query(q_rand_union).unwrap()).unwrap();
    let opt_ru = Optimizer { estimator: None }.optimize_in(alg_ru.pattern, &GraphName::Default);
    let dbg_ru = format!("{opt_ru:?}");
    assert_eq!(
        dbg_ru.matches("\"RAND\"").count(),
        1,
        "RAND() must never be duplicated across Union branches: {dbg_ru}"
    );

    // 6. 正例: Union 其中一支被 null-rejecting Filter 消除为 Values([]) -> B 保留
    let q_union_prune = "PREFIX : <http://e/> SELECT ?s ?r WHERE { { ?s :r ?r } UNION { ?s :other ?ov } FILTER(?r = :rv) }";
    let pruned_rows = assert_query_parity(&ds, q_union_prune);
    assert_eq!(pruned_rows.len(), 1);
    let alg_up = algebra::translate(&parse_query(q_union_prune).unwrap()).unwrap();
    let json_up = explain_plan(&ds, &alg_up, &ExecConfig::default()).unwrap();
    assert!(
        !json_up.contains("\"Union\""),
        "expected dead Union branch to be pruned, got plan={json_up}"
    );
}

#[test]
fn t007_values_and_in_distribution_symmetry_and_guards() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let g1 = Some(NamedNode::new("http://e/g1"));
        let g_empty_check = Some(NamedNode::new("http://e/gEmpty"));
        for (s, p, o, g) in [
            (iri("http://e/s1"), "http://e/p", iri("http://e/c1"), None),
            (iri("http://e/s2"), "http://e/q", iri("http://e/c2"), None),
            (
                iri("http://e/s3"),
                "http://e/p",
                iri("http://e/c3"),
                g1.clone(),
            ),
            (
                iri("http://e/s4"),
                "http://e/tag",
                lit_lang("hi", "EN"),
                None,
            ),
            (iri("http://e/s5"), "http://e/num", lit_dec("1.0"), None),
            (
                iri("http://e/gx"),
                "http://e/marker",
                iri("http://e/m"),
                g_empty_check,
            ),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. FILTER(?o IN (:c1, :c2)) -> Join(Values, Union) 穿透进 Union 分支
    let q_in_union = "PREFIX : <http://e/> SELECT ?s ?o WHERE { { ?s :p ?o } UNION { ?s :q ?o } FILTER(?o IN (:c1, :c2)) }";
    assert_eq!(assert_query_parity(&ds, q_in_union).len(), 2);
    let dbg_iu = opt_str(q_in_union);
    assert!(
        dbg_iu.contains("Union(Join") && dbg_iu.contains("Values"),
        "expected FILTER IN -> Values pushed inside Union branches, got {dbg_iu}"
    );

    // 2. M3 对称性: VALUES 写在后侧 ({ ... } UNION { ... } VALUES ?o { :c1 :c2 }) 同样穿透 Union 且保留 UNDEF
    let q_rhs_values = "PREFIX : <http://e/> SELECT ?s ?o WHERE { { ?s :p ?o } UNION { ?s :q ?o } VALUES ?o { :c1 UNDEF } }";
    let rows_rv = assert_query_parity(&ds, q_rhs_values);
    assert_eq!(rows_rv.len(), 3); // :c1 on p plus UNDEF matching :c1 (p) and :c2 (q)
    let dbg_rv = opt_str(q_rhs_values);
    assert!(
        dbg_rv.contains("Union(Join") && dbg_rv.contains("Values"),
        "expected right-hand VALUES to distribute across Union branches, got {dbg_rv}"
    );

    // 3. FILTER(?num IN (1)) 与 FILTER(?tag IN ("hi"@en)) 数值/语言标签负控保留语义
    assert_eq!(
        assert_query_parity(
            &ds,
            "PREFIX : <http://e/> SELECT ?s WHERE { ?s :num ?n FILTER(?n IN (1)) }"
        )
        .len(),
        0,
        "IN uses sameTerm in SPARQL: 1.0 decimal != 1 integer"
    );
    assert_eq!(
        assert_query_parity(
            &ds,
            "PREFIX : <http://e/> SELECT ?s WHERE { ?s :tag ?t FILTER(?t IN (\"hi\"@en)) }"
        )
        .len(),
        1,
        "IN on @lang must preserve case-insensitive matching"
    );

    // 4. LeftJoin 左未必绑共享变量防错穿 + GRAPH ?g 目录防错拆 + 空 IN() 吸收
    let q_lj_undef_guard = "PREFIX : <http://e/> SELECT ?s ?r WHERE { ?s :p ?o . OPTIONAL { ?s :opt ?r } VALUES ?r { :rv UNDEF } }";
    assert!(!assert_query_parity(&ds, q_lj_undef_guard).is_empty());

    let q_graph_var =
        "PREFIX : <http://e/> SELECT ?g WHERE { VALUES ?g { :g1 :gMissing } GRAPH ?g {} }";
    let grows = assert_query_parity(&ds, q_graph_var);
    assert_eq!(grows.len(), 1, "GRAPH ?g must follow dataset catalog");

    let q_empty_in = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER(?o IN ()) }";
    assert!(assert_query_parity(&ds, q_empty_in).is_empty());
}

#[test]
fn t009_dual_track_equivalence_closure_and_numeric_lang_guards() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for (s, p, o) in [
            (iri("http://e/s1"), "http://e/p", iri("http://e/c1")),
            (iri("http://e/s1"), "http://e/q", iri("http://e/c1")),
            (iri("http://e/s1"), "http://e/lang", lit_lang("hi", "EN")),
            (iri("http://e/s1"), "http://e/lang2", lit_lang("hi", "en")),
            (iri("http://e/s1"), "http://e/n1", lit_int("1")),
            (iri("http://e/s1"), "http://e/n2", lit_dec("1.0")),
            (iri("http://e/s2"), "http://e/p", iri("http://e/c2")),
            (iri("http://e/s2"), "http://e/q", iri("http://e/c2")),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g: None,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. 正例: safe FILTER(?a = ?b && ?a = :c1) 及 sameTerm(?a, ?b) 推导派生 FILTER(?b = :c1)
    let q_eq = "PREFIX : <http://e/> SELECT ?s ?a ?b WHERE { ?s :p ?a . ?s :q ?b . FILTER(?a = ?b && ?a = :c1) }";
    assert_eq!(assert_query_parity(&ds, q_eq).len(), 1);
    let dbg_eq = opt_str(q_eq);
    // 确保原 Eq(?a, ?b) 保留 (m3 红线) 且派生出 ?b = :c1（仅一次，不 8 轮重复爆炸）
    assert!(
        dbg_eq.contains("Eq(Variable(Variable(\"a\")), Variable(Variable(\"b\")))")
            || dbg_eq.contains("Eq(Variable(Variable(\"b\")), Variable(Variable(\"a\")))"),
        "ExactEqUF must preserve original ?a = ?b: {dbg_eq}"
    );
    assert_eq!(
        dbg_eq.matches("http://e/c1").count(),
        4,
        "expected :c1 injected into BGP x2 + Extend x2 across bounded rounds (got {dbg_eq})"
    );
    assert!(
        dbg_eq.contains("Iri(\"http://e/c1\")"),
        "expected IRI constant injected into BGP: {dbg_eq}"
    );

    let q_st = "PREFIX : <http://e/> SELECT ?s ?a ?b WHERE { ?s :p ?a . ?s :q ?b . FILTER(sameTerm(?a, ?b) && sameTerm(?a, :c1)) }";
    assert_eq!(assert_query_parity(&ds, q_st).len(), 1);
    let dbg_st = opt_str(q_st);
    assert!(
        dbg_st.matches("http://e/c1").count() >= 2,
        "expected sameTerm transitive closure on ?b: {dbg_st}"
    );

    // 2. 反例: 1 = 1.0 数值塔与 @en/@EN 绝不词法替换或删除原 =
    let q_num = "PREFIX : <http://e/> SELECT ?s ?a ?b WHERE { ?s :n1 ?a . ?s :n2 ?b . FILTER(?a = ?b && ?a = 1) }";
    let num_rows = assert_query_parity(&ds, q_num);
    assert_eq!(num_rows.len(), 1);
    assert_eq!(num_rows[0][0], ("a".into(), lit_int("1")));
    assert_eq!(num_rows[0][1], ("b".into(), lit_dec("1.0")));
    let dbg_num = opt_str(q_num);
    assert!(
        !dbg_num.contains("Term(Literal(Literal { lexical: \"1\"") || dbg_num.contains("Eq("),
        "numeric = must remain intact: {dbg_num}"
    );

    let q_lang = "PREFIX : <http://e/> SELECT ?s ?a ?b WHERE { ?s :lang ?a . ?s :lang2 ?b . FILTER(?a = ?b && ?a = \"hi\"@en) }";
    let lang_rows = assert_query_parity(&ds, q_lang);
    assert_eq!(lang_rows.len(), 1);
    assert_eq!(lang_rows[0][0], ("a".into(), lit_lang("hi", "EN")));
}

#[test]
fn t010_algebraic_identities_dedup_and_scoped_cse_isolation() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let g1 = Some(NamedNode::new("http://e/g1"));
        let g2 = Some(NamedNode::new("http://e/g2"));
        for (s, p, o, g) in [
            (
                iri("http://e/s1"),
                "http://e/p",
                iri("http://e/hello_world"),
                None,
            ),
            (iri("http://e/s1"), "http://e/q", iri("http://e/o2"), None),
            (iri("http://e/s1"), "http://e/p", iri("http://e/g_val"), g1),
            (iri("http://e/s1"), "http://e/p", iri("http://e/g_val"), g2),
            (iri("http://e/s1"), "http://e/p1", iri("http://e/v"), None),
            (iri("http://e/s1"), "http://e/p2", iri("http://e/v"), None),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let opt = Optimizer { estimator: None };
    // 1. Empty 1-row unit identity vs Values([]) 0-row annihilator
    let empty_join = GraphPattern::Join(
        Box::new(GraphPattern::Empty),
        Box::new(GraphPattern::Bgp(vec![TriplePattern {
            s: TermPat::Var("s".into()),
            p: PredicatePat::Iri("http://e/p".into()),
            o: TermPat::Var("o".into()),
        }])),
    );
    assert!(matches!(
        opt.optimize_in(empty_join, &GraphName::Default),
        GraphPattern::Bgp(_)
    ));
    let zero_join = GraphPattern::Join(
        Box::new(GraphPattern::Bgp(vec![TriplePattern {
            s: TermPat::Var("s".into()),
            p: PredicatePat::Iri("http://e/p".into()),
            o: TermPat::Var("o".into()),
        }])),
        Box::new(GraphPattern::Values {
            vars: vec![Variable("x".into())],
            rows: vec![],
        }),
    );
    assert!(matches!(
        opt.optimize_in(zero_join, &GraphName::Default),
        GraphPattern::Values { rows, .. } if rows.is_empty()
    ));
    let anti_empty = GraphPattern::AntiJoin {
        left: Box::new(GraphPattern::Bgp(vec![TriplePattern {
            s: TermPat::Var("s".into()),
            p: PredicatePat::Iri("http://e/p".into()),
            o: TermPat::Var("o".into()),
        }])),
        right: Box::new(GraphPattern::Empty),
    };
    assert!(matches!(
        opt.optimize_in(anti_empty, &GraphName::Default),
        GraphPattern::Values { rows, .. } if rows.is_empty()
    ));

    // 2. 单图 Bgp 去重 vs 默认图 & 复杂 PredicatePat::Path 多重集 4x 保真
    let q_named_dup =
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { GRAPH :g1 { ?s :p ?o . ?s :p ?o } }";
    let dbg_nd = opt_str(q_named_dup);
    assert_eq!(
        dbg_nd.matches("TriplePattern").count(),
        1,
        "named graph dup must dedup: {dbg_nd}"
    );
    let q_path_dup =
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s (:p1|:p2) ?o . ?s (:p1|:p2) ?o }";
    let path_rows = assert_query_parity(&ds, q_path_dup);
    assert_eq!(
        path_rows.len(),
        4,
        "duplicate complex PredicatePat::Path must keep 2x2=4 multiset!"
    );

    // 3. 安全作用域 CSE: 显式 Project 下提取 __rena_cse_N，不泄露结果列
    let q_cse = "PREFIX : <http://e/> SELECT ?s ?n1 WHERE { ?s :p ?o . BIND((STRLEN(STR(?o)) + 1) * 2 AS ?n1) FILTER((STRLEN(STR(?o)) + 1) * 2 > 10) }";
    let cse_rows = assert_query_parity(&ds, q_cse);
    assert_eq!(cse_rows.len(), 1);
    assert!(!cse_rows[0]
        .iter()
        .any(|(k, _)| k.starts_with("__rena_cse_")));
    let dbg_cse = opt_str(q_cse);
    assert!(
        dbg_cse.contains("__rena_cse_"),
        "expected CSE variable inside explicit Project: {dbg_cse}"
    );

    // 4. 负控: CONSTRUCT / Distinct(Filter(Bgp)) / RAND() / 中间重绑绝不注入 __rena_cse_
    let q_construct = "PREFIX : <http://e/> CONSTRUCT { ?s :p ?o } WHERE { ?s :p ?o FILTER((STRLEN(STR(?o)) + 1) * 2 > 10 && (STRLEN(STR(?o)) + 1) * 2 < 1000) }";
    let dbg_con = opt_str(q_construct);
    assert!(
        !dbg_con.contains("__rena_cse_"),
        "CONSTRUCT lacks outer Project, must not CSE: {dbg_con}"
    );

    let raw_distinct = GraphPattern::Distinct(Box::new(GraphPattern::Filter {
        expr: Expr::Gt(
            Box::new(Expr::Mul(
                Box::new(Expr::Add(
                    Box::new(Expr::FunctionCall {
                        iri: NamedNode::new("STRLEN"),
                        args: vec![Expr::FunctionCall {
                            iri: NamedNode::new("STR"),
                            args: vec![Expr::Variable(Variable("o".into()))],
                        }],
                    }),
                    Box::new(Expr::Term(lit_int("1"))),
                )),
                Box::new(Expr::Term(lit_int("2"))),
            )),
            Box::new(Expr::Term(lit_int("0"))),
        ),
        inner: Box::new(GraphPattern::Extend {
            inner: Box::new(GraphPattern::Bgp(vec![TriplePattern {
                s: TermPat::Var("s".into()),
                p: PredicatePat::Iri("http://e/p".into()),
                o: TermPat::Var("o".into()),
            }])),
            var: Variable("n1".into()),
            expr: Expr::Mul(
                Box::new(Expr::Add(
                    Box::new(Expr::FunctionCall {
                        iri: NamedNode::new("STRLEN"),
                        args: vec![Expr::FunctionCall {
                            iri: NamedNode::new("STR"),
                            args: vec![Expr::Variable(Variable("o".into()))],
                        }],
                    }),
                    Box::new(Expr::Term(lit_int("1"))),
                )),
                Box::new(Expr::Term(lit_int("2"))),
            ),
        }),
    }));
    let out_dist = opt.optimize_in(raw_distinct, &GraphName::Default);
    assert!(
        !format!("{out_dist:?}").contains("__rena_cse_"),
        "Distinct without outer Project must not CSE"
    );
}

#[test]
fn t012_subquery_unnesting_group_pushdown_and_pruning() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let g1 = Some(NamedNode::new("http://e/g1"));
        for (s, p, o, g) in [
            (iri("http://e/s1"), "http://e/p", iri("http://e/o1"), None),
            (iri("http://e/s1"), "http://e/score", lit_int("10"), None),
            (iri("http://e/s2"), "http://e/p", iri("http://e/o2"), None),
            (iri("http://e/s2"), "http://e/score", lit_int("20"), None),
            (iri("http://e/s3"), "http://e/p", iri("http://e/o3"), None),
            (iri("http://e/s3"), "http://e/score", lit_int("30"), None),
            (iri("http://e/gs1"), "http://e/p", iri("http://e/go1"), g1),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. 扁平 Subquery α-重命名展开（外层 ?sc 与内层未投影 ?sc 冲突绝不串味）
    let q_flat = "PREFIX : <http://e/> SELECT ?s ?o ?sc WHERE { { SELECT ?s ?o WHERE { ?s :p ?o . ?s :score ?sc } } BIND(999 AS ?sc) }";
    let flat_rows = assert_query_parity(&ds, q_flat);
    assert_eq!(flat_rows.len(), 3);
    let dbg_flat = opt_str(q_flat);
    assert!(
        !dbg_flat.contains("Subquery {"),
        "flat subquery should unnest: {dbg_flat}"
    );
    assert!(
        dbg_flat.contains("__rena_sq_"),
        "conflicting unprojected ?sc must alpha-rename: {dbg_flat}"
    );

    // 2. SELECT * 扁平 Subquery 去双层并展开
    let q_star = "PREFIX : <http://e/> SELECT ?s ?alias WHERE { { SELECT * WHERE { ?s :p ?o . BIND(?o AS ?alias) } } }";
    assert_eq!(assert_query_parity(&ds, q_star).len(), 3);
    assert!(!opt_str(q_star).contains("Subquery {"));

    // 3. VALUES / 常量等值对称无 UNDEF 幂等下推入 Group 与 Distinct（唯一 elide，重复保留外层 Join 保多重集）
    let q_grp_l = "PREFIX : <http://e/> SELECT ?s ?cnt WHERE { VALUES ?s { :s1 :s2 } { SELECT ?s (COUNT(?o) AS ?cnt) WHERE { ?s :p ?o } GROUP BY ?s } }";
    let q_grp_r = "PREFIX : <http://e/> SELECT ?s ?cnt WHERE { { SELECT ?s (COUNT(?o) AS ?cnt) WHERE { ?s :p ?o } GROUP BY ?s } VALUES ?s { :s1 :s2 :s2 } }";
    assert_eq!(assert_query_parity(&ds, q_grp_l).len(), 2);
    assert_eq!(assert_query_parity(&ds, q_grp_r).len(), 3);
    let dbg_gl = opt_str(q_grp_l);
    assert!(
        dbg_gl.contains("Group {") && !dbg_gl.starts_with("Project { inner: Join(Values"),
        "expected unique Values elided into Group: {dbg_gl}"
    );
    let dbg_gr = opt_str(q_grp_r);
    assert!(
        dbg_gr.contains("Group { inner: Join("),
        "expected deduped Values pushed inside Group while keeping multiset outer Join: {dbg_gr}"
    );
    let q_dist = "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT DISTINCT ?s WHERE { ?s :p ?o } } VALUES ?s { :s1 :s2 } }";
    assert_eq!(assert_query_parity(&ds, q_dist).len(), 2);

    // 4. 非 Distinct 下死 Extend 裁剪 vs Distinct(Project)/UNDEF/Limit 负控
    let q_dead_ext = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . BIND(?o AS ?dead_ext) }";
    assert_eq!(assert_query_parity(&ds, q_dead_ext).len(), 3);
    assert!(
        !opt_str(q_dead_ext).contains("dead_ext"),
        "dead Extend must prune"
    );

    // 负控: VALUES 含 UNDEF 与 Group 连接若错误下推会将 4 行变成 3 行
    let q_grp_undef = "PREFIX : <http://e/> SELECT ?s ?cnt WHERE { { SELECT ?s (COUNT(?o) AS ?cnt) WHERE { ?s :p ?o } GROUP BY ?s } VALUES ?s { :s1 UNDEF } }";
    assert_eq!(assert_query_parity(&ds, q_grp_undef).len(), 4);

    // 负控: Slice / Distinct 下禁止死列裁剪
    let q_limit =
        "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { ?s :p ?o } LIMIT 1 } }";
    assert!(
        opt_str(q_limit).contains("Slice {"),
        "LIMIT subquery must preserve Slice: {}",
        opt_str(q_limit)
    );
    assert_eq!(assert_query_parity(&ds, q_limit).len(), 1);

    let q_dist_ext =
        "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT DISTINCT ?s ?o WHERE { ?s :p ?o } } }";
    assert_eq!(assert_query_parity(&ds, q_dist_ext).len(), 3);
    let opt = Optimizer { estimator: None };
    let manual_dist = GraphPattern::Project {
        projection: vec![Variable("s".into())],
        inner: Box::new(GraphPattern::Distinct(Box::new(GraphPattern::Extend {
            inner: Box::new(GraphPattern::Bgp(vec![TriplePattern {
                s: TermPat::Var("s".into()),
                p: PredicatePat::Iri("http://e/p".into()),
                o: TermPat::Var("o".into()),
            }])),
            var: Variable("dead_under_distinct".into()),
            expr: Expr::Term(iri("http://e/v")),
        }))),
    };
    assert!(
        format!("{:?}", opt.optimize_in(manual_dist, &GraphName::Default))
            .contains("dead_under_distinct"),
        "Extend under Distinct must never be pruned"
    );

    // 负控: Minus / Service / Graph(Variable) 禁展开
    let q_gvar =
        "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { GRAPH ?g { ?s :p ?o } } } }";
    assert_eq!(assert_query_parity(&ds, q_gvar).len(), 1);
    assert!(
        opt_str(q_gvar).contains("Subquery {"),
        "Graph(Variable) subquery must stay"
    );
}

#[test]
fn t013_exists_semijoin_decorrelation_and_3path_stream() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let g1 = Some(NamedNode::new("http://e/g1"));
        for (s, p, o, g) in [
            (iri("http://e/s1"), "http://e/p", iri("http://e/o1"), None),
            (iri("http://e/s1"), "http://e/q", iri("http://e/r1"), None),
            (
                iri("http://e/s1"),
                "http://e/tag",
                lit_lang("hi", "EN"),
                None,
            ),
            (iri("http://e/s1"), "http://e/k1", iri("http://e/a"), None),
            (iri("http://e/s1"), "http://e/k2", iri("http://e/b"), None),
            (iri("http://e/s2"), "http://e/p", iri("http://e/o2"), None),
            (
                iri("http://e/s2"),
                "http://e/tag",
                lit_lang("hi", "en"),
                None,
            ),
            (iri("http://e/s2"), "http://e/k1", iri("http://e/a"), None),
            (iri("http://e/s3"), "http://e/p", iri("http://e/o3"), None),
            (iri("http://e/s4"), "http://e/p", iri("http://e/o4"), None),
            (
                iri("http://e/s4"),
                "http://e/k1",
                iri("http://e/other"),
                None,
            ),
            (iri("http://e/r1"), "http://e/k1", iri("http://e/a"), None),
            (iri("http://e/r1"), "http://e/k2", iri("http://e/b"), None),
            (
                iri("http://e/r1"),
                "http://e/rhsTag",
                lit_lang("hi", "en"),
                None,
            ),
            (iri("http://e/r2"), "http://e/k1", iri("http://e/a"), None),
            (iri("http://e/r2"), "http://e/k2", iri("http://e/c"), None),
            (
                iri("http://e/gs1"),
                "http://e/p",
                iri("http://e/go1"),
                g1.clone(),
            ),
            (
                iri("http://e/gs1"),
                "http://e/q",
                iri("http://e/gq1"),
                g1.clone(),
            ),
            (iri("http://e/gs2"), "http://e/p", iri("http://e/go2"), g1),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. Safe EXISTS / NOT EXISTS -> SemiJoin / AntiJoin + GRAPH <G> 上下文保真
    let q_ex = "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?o FILTER EXISTS { ?s :q ?y } }";
    let alg_ex = algebra::translate(&parse_query(q_ex).unwrap()).unwrap();
    let plan_ex = explain_plan(&ds, &alg_ex, &ExecConfig::default()).unwrap();
    assert!(
        plan_ex.contains("\"SemiJoin\""),
        "expected SemiJoin plan: {plan_ex}"
    );
    assert_eq!(assert_query_parity(&ds, q_ex).len(), 1);

    let q_nex = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER NOT EXISTS { ?s :q ?y } }";
    let alg_nex = algebra::translate(&parse_query(q_nex).unwrap()).unwrap();
    let plan_nex = explain_plan(&ds, &alg_nex, &ExecConfig::default()).unwrap();
    assert!(
        plan_nex.contains("\"AntiJoin\""),
        "expected AntiJoin plan: {plan_nex}"
    );
    assert_eq!(assert_query_parity(&ds, q_nex).len(), 3);

    // 验证优化后物理执行 exists_evals == 0
    {
        let opt =
            Optimizer { estimator: None }.optimize_in(alg_ex.pattern.clone(), &GraphName::Default);
        let op = rena_sparql::exec::physical::plan(&opt).unwrap();
        let g = ds.default_graph().unwrap();
        let named: Vec<NamedNode> = g.named_graphs().collect();
        let exists_evals = std::sync::atomic::AtomicUsize::new(0);
        let rows_seen = std::cell::Cell::new(0u64);
        let ctx = rena_sparql::exec::physical::ExecCtx {
            graph: &g,
            named_graphs: &named,
            service_executor: None,
            union_default: false,
            now_lexical: "2026-12-15T00:00:00Z".into(),
            active_graph: GraphName::Default,
            active_default_graph: None,
            from_default: Vec::new(),
            from_named: Vec::new(),
            exists_evals: &exists_evals,
            max_exists_evals: rena_sparql::exec::physical::MAX_EXISTS_EVALS,
            rows_seen: &rows_seen,
            exec_deadline: std::time::Instant::now()
                + rena_sparql::exec::physical::MAX_EXEC_WALLCLOCK,
            union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
            knn_ann_cache: std::rc::Rc::default(),
            custom_fn: None,
            embedding_index: None,
            score_registry: None,
            score_stats: None,
        };
        let rows = rena_sparql::exec::physical::execute(&op, &ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(exists_evals.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    let q_graph = "PREFIX : <http://e/> SELECT ?s WHERE { GRAPH :g1 { ?s :p ?o FILTER EXISTS { ?s :q ?y } } }";
    let alg_g = algebra::translate(&parse_query(q_graph).unwrap()).unwrap();
    assert!(explain_plan(&ds, &alg_g, &ExecConfig::default())
        .unwrap()
        .contains("\"SemiJoin\""));
    assert_eq!(assert_query_parity(&ds, q_graph).len(), 1);

    // 2. 三路径 exec 覆盖: 无共享变量单次探针(Path B)、多键 UNBOUND x right_bound + @lang 桶(Path C)
    assert_eq!(
        assert_query_parity(
            &ds,
            "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { :s1 :q ?y } }"
        )
        .len(),
        4
    );
    assert_eq!(assert_query_parity(&ds, "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER NOT EXISTS { :noMatch :q ?y } }").len(), 4);

    let q_multi_undef = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . OPTIONAL { ?s :k1 ?k1 } OPTIONAL { ?s :k2 ?k2 } FILTER EXISTS { ?r :k1 ?k1 . ?r :k2 ?k2 } }";
    let multi_rows = assert_query_parity(&ds, q_multi_undef);
    assert_eq!(
        multi_rows.len(),
        3,
        "s1, s2 (k2=UNBOUND), s3 (k1=k2=UNBOUND) match; s4 must not"
    );

    let q_lang_join = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o ; :tag ?t FILTER EXISTS { :r1 :rhsTag ?t . :r1 :k1 ?k1 } }";
    assert_eq!(assert_query_parity(&ds, q_lang_join).len(), 2);

    // 3. §18.6 严格负控（不得转为 SemiJoin / AntiJoin）
    for (label, q_guard) in [
        ("nested_subquery", "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { { SELECT ?s WHERE { ?s :q ?y } } } }"),
        ("path_in_bgp", "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { ?s :q+ ?y } }"),
        ("extend", "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { ?s :q ?y . BIND(:z AS ?b) } }"),
        ("leftjoin", "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { ?s :q ?y OPTIONAL { ?s :k1 ?k } } }"),
        ("values", "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { VALUES ?y { :r1 } ?s :q ?y } }"),
        ("bound_outer", "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { ?s :q ?y FILTER(BOUND(?s)) } }"),
        ("graph_var", "PREFIX : <http://e/> SELECT ?s WHERE { GRAPH ?g { ?s :p ?o FILTER EXISTS { ?s :q ?y } } }"),
    ] {
        let dbg = opt_str(q_guard);
        assert!(
            !dbg.contains("SemiJoin") && !dbg.contains("AntiJoin"),
            "§18.6 guard '{label}' must stay exists_match, got {dbg}"
        );
        assert_query_parity(&ds, q_guard);
    }
}

#[test]
fn t014_carbon_gate2_regressions_exists_vars_lang_graph_cse() {
    let ds = MemoryDataset::new(1);
    let int_lit = |v: i64| {
        Term::Literal(rena_rdf::term::Literal {
            lexical: v.to_string(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,
            dir: None,
        })
    };
    {
        let mut tx = ds.begin_write().unwrap();
        let g1 = Some(NamedNode::new("http://e/g1"));
        for (s, p, o, g) in [
            (iri("http://e/s1"), "http://e/p", int_lit(10), None),
            (iri("http://e/s1"), "http://e/q", int_lit(11), None),
            (iri("http://e/s2"), "http://e/p", int_lit(10), None),
            (iri("http://e/s2"), "http://e/q", int_lit(99), None),
            (iri("http://e/s1"), "http://e/v", int_lit(5), None),
            (iri("http://e/s1"), "http://e/v", int_lit(6), None),
            (iri("http://e/s2"), "http://e/v", int_lit(5), None),
            (iri("http://e/s2"), "http://e/v", int_lit(6), None),
            (
                iri("http://e/l1"),
                "http://e/lp",
                lit_lang("hi", "EN"),
                None,
            ),
            (
                iri("http://e/l1"),
                "http://e/lq",
                lit_lang("hi", "en"),
                None,
            ),
            (
                iri("http://e/l2"),
                "http://e/lp",
                lit_lang("hi", "en"),
                None,
            ),
            (
                iri("http://e/l2"),
                "http://e/lq",
                lit_lang("hi", "en"),
                None,
            ),
            (iri("http://e/gs1"), "http://e/gp", iri("http://e/go"), g1),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. Blocking #1: BIND((?a+1) AS ?b) + FILTER(!EXISTS { ?s :q ?b }) 不得误裁 ?b
    let q_filter_not_exists = "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { ?s :p ?a . BIND((?a + 1) AS ?b) . FILTER(!EXISTS { ?s :q ?b }) } } }";
    let r1 = assert_query_parity(&ds, q_filter_not_exists);
    assert_eq!(r1.len(), 1, "only :s2 lacks :q 11; got {r1:?}");

    // 2. Blocking #1: BIND(EXISTS { ?s :q ?b } AS ?d) 不得误裁 ?b
    let q_bind_exists = "PREFIX : <http://e/> SELECT ?s ?d WHERE { { SELECT ?s ?d WHERE { ?s :p ?a . BIND((?a + 1) AS ?b) . BIND(EXISTS { ?s :q ?b } AS ?d) } } }";
    let r2 = assert_query_parity(&ds, q_bind_exists);
    assert_eq!(r2.len(), 2);

    // 3. Blocking #1: Group + HAVING(EXISTS { ?s :q ?agg }) 与外层 BIND(EXISTS { ?s :q ?agg } AS ?d) 不得误裁 ?agg
    let q_having_exists = "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { { SELECT ?s (SUM(?v) AS ?agg) WHERE { ?s :v ?v } GROUP BY ?s HAVING(EXISTS { ?s :q ?agg }) } } } }";
    let r3 = assert_query_parity(&ds, q_having_exists);
    assert_eq!(
        r3.len(),
        1,
        "only :s1 has :q 11 matching SUM(?v); got {r3:?}"
    );

    let q_group_bind_exists = "PREFIX : <http://e/> SELECT ?s ?d WHERE { { SELECT ?s ?d WHERE { { SELECT ?s (SUM(?v) AS ?agg) WHERE { ?s :v ?v } GROUP BY ?s } BIND(EXISTS { ?s :q ?agg } AS ?d) } } }";
    let r4 = assert_query_parity(&ds, q_group_bind_exists);
    assert_eq!(r4.len(), 2);

    // 4. Blocking #1: CSE 与外层 EXISTS 联动保持语义等价（__rena_cse_* 避让由 rewrite::tests 直测）
    let q_cse_exists_var = "PREFIX : <http://e/> SELECT ?s ?y ?z WHERE { ?s :p ?a . BIND((?a + 1) AS ?y) . BIND((?a + 1) AS ?z) . FILTER(EXISTS { ?s :q ?y }) }";
    let r_cse = assert_query_parity(&ds, q_cse_exists_var);
    assert_eq!(r_cse.len(), 1, "only :s1 has :q 11; got {r_cse:?}");

    // 5. Blocking #2: @lang 原串大小写保护（FILTER(LANG(?y) = "en") 禁转 SemiJoin）
    let q_lang_case = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :lp ?y . FILTER EXISTS { ?s :lq ?y . FILTER(LANG(?y) = \"en\") } }";
    let dbg_lang = opt_str(q_lang_case);
    assert!(
        !dbg_lang.contains("SemiJoin") && !dbg_lang.contains("AntiJoin"),
        "LANG(?y) inside EXISTS must prevent SemiJoin rewrite: {dbg_lang}"
    );
    let r5 = assert_query_parity(&ds, q_lang_case);
    assert_eq!(
        r5.len(),
        1,
        "only :l2 with \"hi\"@en matches LANG(?y)=\"en\"; got {r5:?}"
    );

    let q_langmatches = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :lp ?y . FILTER EXISTS { ?s :lq ?y . FILTER(LANG(?y) = \"EN\" && LANGMATCHES(LANG(?y), \"en\")) } }";
    assert!(!opt_str(q_langmatches).contains("SemiJoin"));
    assert_eq!(assert_query_parity(&ds, q_langmatches).len(), 1);

    // 6. Non-blocking #1: GRAPH ?g 下禁止扁平子查询
    let q_gv =
        "PREFIX : <http://e/> SELECT ?s WHERE { GRAPH ?g { { SELECT ?s WHERE { ?s :gp ?go } } } }";
    assert!(
        opt_str(q_gv).contains("Subquery {"),
        "Subquery under GRAPH ?g must not be unnested"
    );
    assert_eq!(assert_query_parity(&ds, q_gv).len(), 1);

    // 7. Convergence fix #1: Join(Bgp, Bgp) 无空白节点融合为单 Bgp（含空白节点负控由 rewrite::tests 直测）
    let q_fuse =
        "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { ?s :p ?a } } { ?s :q ?b } }";
    let dbg_fuse = opt_str(q_fuse);
    assert!(
        !dbg_fuse.contains("Join("),
        "flat Join(Bgp, Bgp) without bnodes should fuse to single Bgp: {dbg_fuse}"
    );
    assert_eq!(assert_query_parity(&ds, q_fuse).len(), 2);

    let q_anon_bnode_parity =
        "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { ?s :p [] } } { ?s :v ?v } }";
    assert_eq!(assert_query_parity(&ds, q_anon_bnode_parity).len(), 4);
    let _ = assert_query_parity(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { { SELECT ?s WHERE { ?s :p _:b0 } } { ?s :v ?v } }",
    );
}

#[test]
fn t015_in_constants_pred_tripleterm_and_in_dedup() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let tt_other = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
            iri("http://e/other"),
            NamedNode::new("http://e/q"),
            iri("http://e/r"),
        )));
        let tt_target = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
            iri("http://e/target2"),
            NamedNode::new("http://e/q"),
            iri("http://e/r"),
        )));
        for (s, p, o, g) in [
            (
                iri("http://e/p1"),
                "http://e/p",
                iri("http://e/target1"),
                None,
            ),
            (
                iri("http://e/p1"),
                "http://e/otherPred",
                iri("http://e/z"),
                None,
            ),
            (
                iri("http://e/p2"),
                "http://e/p",
                iri("http://e/target2"),
                None,
            ),
            (
                iri("http://e/p2"),
                "http://e/target2",
                iri("http://e/z"),
                None,
            ),
            (iri("http://e/p1"), "http://e/w", tt_other, None),
            (iri("http://e/p2"), "http://e/w", tt_target, None),
            (
                iri("http://e/p1"),
                "http://e/str",
                Term::Literal(rena_rdf::term::Literal {
                    lexical: "dup".into(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
                None,
            ),
        ] {
            tx.insert(&Quad {
                s,
                p: NamedNode::new(p),
                o,
                g,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. Carbon R2 #1: 谓语变量 ?s ?v :z 绝不可被漏检导致幻影行
    let q_pred_var =
        "PREFIX : <http://e/> SELECT ?s ?v WHERE { ?s :p ?v . ?s ?v :z . FILTER(?v = :target1) }";
    assert_eq!(assert_query_parity(&ds, q_pred_var).len(), 0);

    let q_pred_var_sq = "PREFIX : <http://e/> SELECT ?s ?v WHERE { { SELECT ?s ?v WHERE { ?s :p ?v } } { ?s ?v :z } FILTER(?v = :target1) }";
    assert_eq!(assert_query_parity(&ds, q_pred_var_sq).len(), 0);

    let q_pred_var_hit =
        "PREFIX : <http://e/> SELECT ?s ?v WHERE { ?s :p ?v . ?s ?v :z . FILTER(?v = :target2) }";
    assert_eq!(assert_query_parity(&ds, q_pred_var_hit).len(), 1);

    // 2. Carbon R2 #1: RDF 1.2 TripleTerm <<(?v :q :r)>> 嵌套变量必须计入 mentions_var
    let q_tt = "PREFIX : <http://e/> SELECT ?s ?v WHERE { ?s :p ?v . ?s :w <<( ?v :q :r )>> . FILTER(?v = :target2) }";
    let tt_rows = assert_query_parity(&ds, q_tt);
    assert_eq!(tt_rows.len(), 1);

    // 3. Carbon R2 #2: 重复常量 IN 在单 BGP / Extend / LeftJoin 下严格保多重集基数（=1，非 2）
    let q_in_dup_bgp =
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?v . FILTER(?v IN (:target1, :target1)) }";
    assert_eq!(assert_query_parity(&ds, q_in_dup_bgp).len(), 1);

    let q_in_dup_ext =
        "PREFIX : <http://e/> SELECT ?s ?k WHERE { ?s :p ?v . BIND(1 AS ?k) FILTER(?v IN (:target1, :target1)) }";
    assert_eq!(assert_query_parity(&ds, q_in_dup_ext).len(), 1);

    let q_in_dup_lj =
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?v OPTIONAL { ?s :z ?opt } FILTER(?v IN (:target1, :target1)) }";
    assert_eq!(assert_query_parity(&ds, q_in_dup_lj).len(), 1);

    let q_in_dup_str =
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> PREFIX : <http://e/> SELECT ?s WHERE { ?s :str ?v . FILTER(?v IN (\"dup\", \"dup\"^^xsd:string)) }";
    assert_eq!(assert_query_parity(&ds, q_in_dup_str).len(), 1);
}
