//! Issue `#155` `FlatHashJoin`、`VecAgg` 与 `VecSort` 集成回归（`T012`/`T014`）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use rena_sparql::algebra;
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{set_query_guard, GlobalQueryMemoryPool, QueryGuard};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{
    compile_select_ask_plan, execute_query_with_config, open_compiled_select_stream, Bindings,
    ExecConfig, QueryResult,
};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DEC: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_DBL: &str = "http://www.w3.org/2001/XMLSchema#double";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}
fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}
fn bnode(s: &str) -> Term {
    Term::BlankNode(s.to_string())
}
fn plain(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}
fn lit(lex: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(nn(dt)),
        lang: None,
        dir: None,
    })
}
fn lang_lit(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: None,
        lang: Some(lang.into()),
        dir: None,
    })
}
fn tt(s: Term, p: &str, o: Term) -> Term {
    Term::Triple(Arc::new(TripleTerm::new(s, nn(p), o)))
}
fn ins(dt: &mut dyn WriteTx, mt: &mut dyn WriteTx, s: Term, p: &str, o: Term) {
    let q = Quad::triple(s, nn(p), o);
    dt.insert(&q).unwrap();
    mt.insert(&q).unwrap();
}

fn collect_disk_stream<G: Graph>(
    graph: G,
    sparql: &str,
    cfg: &ExecConfig,
) -> Result<(Vec<String>, Vec<Bindings>, u64), QueryError> {
    let q = parse_query(sparql)?;
    let plan = compile_select_ask_plan(&q, cfg)?.expect("SELECT plan");
    let vars = plan.vars.clone();
    let mut stream = open_compiled_select_stream(graph, &plan, cfg)?;
    let mut buf = Vec::with_capacity(vars.len());
    let mut rows = Vec::new();
    while stream.next_decoded_row(&mut buf)? {
        let mut b = HashMap::new();
        for (i, v) in vars.iter().enumerate() {
            if let Some(t) = buf.get(i).and_then(Option::as_ref) {
                b.insert(v.clone(), t.clone());
            }
        }
        rows.push(b);
    }
    Ok((vars, rows, stream.rows_seen()))
}

fn run_mem_select(
    mem: &MemoryDataset,
    sparql: &str,
    cfg: &ExecConfig,
) -> Result<Vec<Bindings>, QueryError> {
    let alg = algebra::translate(&parse_query(sparql)?)?;
    match execute_query_with_config(mem, &alg, cfg)? {
        QueryResult::Select(rows) => Ok(rows),
        other => panic!("expected Select, got {other:?}"),
    }
}

fn canon_rows(vars: &[String], rows: Vec<Bindings>) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<_> = rows
        .into_iter()
        .map(|r| {
            let mut m = BTreeMap::new();
            for v in vars {
                if let Some(t) = r.get(v) {
                    m.insert(v.clone(), format!("{t:?}"));
                }
            }
            m.into_iter().collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out
}

fn assert_multiset_parity(ds: &DiskDataset, mem: &MemoryDataset, sparql: &str) {
    let cfg = ExecConfig::default();
    let (vars, d_rows, _) = collect_disk_stream(ds.default_graph().unwrap(), sparql, &cfg)
        .unwrap_or_else(|e| panic!("disk error on {sparql}: {e:?}"));
    let m_rows = run_mem_select(mem, sparql, &cfg)
        .unwrap_or_else(|e| panic!("mem error on {sparql}: {e:?}"));
    assert_eq!(
        canon_rows(&vars, d_rows),
        canon_rows(&vars, m_rows),
        "multiset mismatch: {sparql}"
    );
}

fn assert_ordered_parity(ds: &DiskDataset, mem: &MemoryDataset, sparql: &str) {
    let cfg = ExecConfig::default();
    let (vars, d_rows, _) = collect_disk_stream(ds.default_graph().unwrap(), sparql, &cfg)
        .unwrap_or_else(|e| panic!("disk error on {sparql}: {e:?}"));
    let m_rows = run_mem_select(mem, sparql, &cfg)
        .unwrap_or_else(|e| panic!("mem error on {sparql}: {e:?}"));
    assert_eq!(
        d_rows.len(),
        m_rows.len(),
        "ordered len mismatch on {sparql}"
    );
    for (i, (dr, mr)) in d_rows.iter().zip(m_rows.iter()).enumerate() {
        for v in &vars {
            assert_eq!(dr.get(v), mr.get(v), "row {i} var {v} mismatch on {sparql}");
        }
    }
}

#[test]
fn t012_flat_hash_join_multikey_resize_undef_lang_tt_ephemeral_and_empty_err() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 15506).unwrap();
    let mem = MemoryDataset::new(15506);
    {
        let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        for i in 0..320i64 {
            let s = iri(&format!("urn:hl:s:{i}"));
            ins(
                &mut *dt,
                &mut *mt,
                s.clone(),
                "urn:p:k1",
                lit(&(i % 20).to_string(), XSD_INT),
            );
            ins(
                &mut *dt,
                &mut *mt,
                s.clone(),
                "urn:p:k2",
                lit(&(i / 20).to_string(), XSD_INT),
            );
            ins(
                &mut *dt,
                &mut *mt,
                s,
                "urn:p:va",
                lit(&i.to_string(), XSD_INT),
            );
            if i < 200 {
                let t = iri(&format!("urn:hr:t:{i}"));
                ins(
                    &mut *dt,
                    &mut *mt,
                    t.clone(),
                    "urn:p:rk1",
                    lit(&(i % 20).to_string(), XSD_INT),
                );
                ins(
                    &mut *dt,
                    &mut *mt,
                    t.clone(),
                    "urn:p:rk2",
                    lit(&(i / 20).to_string(), XSD_INT),
                );
                ins(
                    &mut *dt,
                    &mut *mt,
                    t,
                    "urn:p:vb",
                    lit(&(i * 10).to_string(), XSD_INT),
                );
            }
        }
        ins(&mut *dt, &mut *mt, iri("urn:u:1"), "urn:p:item", plain("a"));
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:u:1"),
            "urn:p:lk",
            lang_lit("chat", "en"),
        );
        ins(&mut *dt, &mut *mt, iri("urn:u:2"), "urn:p:item", plain("b"));
        ins(&mut *dt, &mut *mt, iri("urn:u:3"), "urn:p:item", plain("c"));
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:u:3"),
            "urn:p:lk",
            tt(iri("urn:s1"), "urn:p:tt", lang_lit("tea", "en")),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:r:1"),
            "urn:p:ritem",
            plain("ra"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:r:1"),
            "urn:p:rk",
            lang_lit("chat", "EN"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:r:2"),
            "urn:p:ritem",
            plain("rb"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:r:3"),
            "urn:p:ritem",
            plain("rc"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:r:3"),
            "urn:p:rk",
            tt(iri("urn:s1"), "urn:p:tt", lang_lit("tea", "EN")),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:err:z"),
            "urn:p:has",
            lit("1", XSD_INT),
        );
        dt.commit().unwrap();
        mt.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let multikey_q = "SELECT ?k1 ?k2 ?a ?b WHERE { \
        { SELECT ?k1 ?k2 ?a WHERE { ?s <urn:p:k1> ?k1 ; <urn:p:k2> ?k2 ; <urn:p:va> ?a } } \
        { SELECT ?k1 ?k2 ?b WHERE { ?t <urn:p:rk1> ?k1 ; <urn:p:rk2> ?k2 ; <urn:p:vb> ?b } } }";
    let plan = compile_select_ask_plan(&parse_query(multikey_q).unwrap(), &ExecConfig::default())
        .unwrap()
        .unwrap();
    assert!(
        format!("{:?}", plan.physical).contains("HashBuildLeftProbeRight"),
        "expected HashJoin in {:?}",
        plan.physical
    );
    assert_multiset_parity(&ds, &mem, multikey_q);

    for q in [
        "SELECT ?x ?rx ?lk WHERE { { SELECT ?x ?lk WHERE { ?x <urn:p:item> ?i OPTIONAL { ?x <urn:p:lk> ?lk } } } { SELECT ?rx ?lk WHERE { ?rx <urn:p:ritem> ?ri OPTIONAL { ?rx <urn:p:rk> ?lk } } } }",
        "SELECT ?dk ?a WHERE { { SELECT ?dk ?a WHERE { ?s <urn:p:va> ?a . BIND(CONCAT(\"dyn:\", STR(?a)) AS ?dk) } } { SELECT ?dk WHERE { VALUES ?dk { \"dyn:5\" \"dyn:42\" \"dyn:999\" } } } }",
    ] {
        assert_multiset_parity(&ds, &mem, q);
    }

    let empty_err_q = "SELECT ?k WHERE { { SELECT ?k WHERE { ?k <urn:none> <urn:none> } } { SELECT ?k WHERE { ?z <urn:p:has> ?w . BIND(<urn:no_such_fn>(?w) AS ?k) } } }";
    let cfg = ExecConfig::default();
    assert!(collect_disk_stream(ds.default_graph().unwrap(), empty_err_q, &cfg).is_err());
    assert!(run_mem_select(&mem, empty_err_q, &cfg).is_err());
}

#[test]
fn t014_vec_agg_ephemeral_lang_migration_ungrouped_0ulp_row5001_and_vec_sort_8192() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 15507).unwrap();
    let mem = MemoryDataset::new(15507);
    {
        let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        for i in 0..2150i64 {
            let s = iri(&format!("urn:g:s:{i:04}"));
            let grp = if i < 2000 {
                iri(&format!("urn:g:k:{}", i % 5))
            } else if i % 2 == 0 {
                lang_lit("lbl", "en")
            } else {
                lang_lit("lbl", "EN")
            };
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:grp", grp);
            ins(
                &mut *dt,
                &mut *mt,
                s.clone(),
                "urn:p:gval",
                lit(&(i % 17).to_string(), XSD_INT),
            );
            ins(
                &mut *dt,
                &mut *mt,
                s,
                "urn:p:gseq",
                lit(&i.to_string(), XSD_INT),
            );
        }
        for i in 0..5500i64 {
            let s = iri(&format!("urn:r:{i:05}"));
            let val = if i < 5000 {
                if i % 10 == 0 {
                    lit("0.5", XSD_DEC)
                } else {
                    lit("1", XSD_INT)
                }
            } else if i == 5001 {
                lit("1e16", XSD_DBL)
            } else if i % 2 == 0 {
                lit("0.1", XSD_DBL)
            } else {
                lit("3", XSD_INT)
            };
            ins(&mut *dt, &mut *mt, s, "urn:p:num", val);
        }
        for i in 0..8500i64 {
            let s = iri(&format!("urn:o:{i:05}"));
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:ok", lit("1", XSD_INT));
            let mix_opt = match i % 8 {
                0 => None,
                1 => Some(bnode(&format!("bo{}", i % 7))),
                2 => Some(iri(&format!("urn:oi:{}", 8500 - i))),
                3 => Some(lang_lit("tag", if i % 16 == 3 { "en" } else { "EN" })),
                4 => Some(lit(&((i % 200) - 100).to_string(), XSD_INT)),
                5 => Some(lit(if i % 32 == 5 { "NaN" } else { "-0.0" }, XSD_DBL)),
                6 => Some(lit("-INF", XSD_DBL)),
                _ => Some(plain(&format!("s{:03}", i % 50))),
            };
            if let Some(m) = mix_opt {
                ins(&mut *dt, &mut *mt, s, "urn:p:mix", m);
            }
        }
        dt.commit().unwrap();
        mt.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    for q in [
        "SELECT ?gk (COUNT(*) AS ?c) (SUM(?v) AS ?s) WHERE { ?x <urn:p:grp> ?grp ; <urn:p:gval> ?v . BIND(CONCAT(\"gk:\", STR(?v)) AS ?gk) } GROUP BY ?gk",
        "SELECT ?grp (COUNT(*) AS ?c) (COUNT(?v) AS ?cv) (COUNT(DISTINCT ?ev) AS ?cd) (SUM(?v) AS ?s) (AVG(?v) AS ?a) (MIN(?v) AS ?mn) (MAX(?v) AS ?mx) WHERE { ?x <urn:p:grp> ?grp ; <urn:p:gval> ?v . BIND(CONCAT(\"ep:\", STR(?v)) AS ?ev) } GROUP BY ?grp",
        "SELECT ?grp (SAMPLE(?ev) AS ?smp) (GROUP_CONCAT(?ev; separator=\"|\") AS ?gc) WHERE { { SELECT ?grp ?ev ?seq WHERE { ?x <urn:p:grp> ?grp ; <urn:p:gval> ?v ; <urn:p:gseq> ?seq . BIND(CONCAT(\"ep:\", STR(?v)) AS ?ev) } ORDER BY ?seq } } GROUP BY ?grp",
        "SELECT (COUNT(*) AS ?c) (COUNT(?x) AS ?cx) (SUM(?x) AS ?sum) (AVG(?x) AS ?avg) (MIN(?x) AS ?mn) (MAX(?x) AS ?mx) (SAMPLE(?x) AS ?smp) (GROUP_CONCAT(?x; separator=\",\") AS ?gc) WHERE { ?s <urn:nonexistent> ?x }",
        "SELECT (COUNT(?n) AS ?c) (MIN(?n) AS ?mn) (MAX(?n) AS ?mx) WHERE { ?s <urn:p:num> ?n }",
    ] {
        assert_multiset_parity(&ds, &mem, q);
    }

    let sum_avg_q = "SELECT (SUM(?n) AS ?sum) (AVG(?n) AS ?avg) (COUNT(?n) AS ?cnt) WHERE { { SELECT ?s ?n WHERE { ?s <urn:p:num> ?n } ORDER BY ?s } }";
    let cfg = ExecConfig::default();
    let (_, d_rows, _) = collect_disk_stream(ds.default_graph().unwrap(), sum_avg_q, &cfg).unwrap();
    let m_rows = run_mem_select(&mem, sum_avg_q, &cfg).unwrap();
    assert_eq!(d_rows.len(), 1);
    assert_eq!(m_rows.len(), 1);
    for var in ["sum", "avg"] {
        let parse_f64 = |b: &Bindings| -> f64 {
            match b.get(var).expect("bound") {
                Term::Literal(l) => l.lexical.parse::<f64>().unwrap(),
                other => panic!("expected literal, got {other:?}"),
            }
        };
        assert_eq!(
            parse_f64(&d_rows[0]).to_bits(),
            parse_f64(&m_rows[0]).to_bits(),
            "0 ULP bit mismatch on {var}"
        );
    }

    let sort_q = "SELECT ?s ?mix ?ephem WHERE { ?s <urn:p:ok> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> OPTIONAL { ?s <urn:p:mix> ?mix } BIND(CONCAT(\"e:\", COALESCE(STR(?mix), \"_\")) AS ?ephem) } ORDER BY ?mix DESC(?ephem) ?s";
    assert_ordered_parity(&ds, &mem, sort_q);
}

#[test]
fn t015_carbon_gate2_vec_filter_unbound_static_err_and_vec_inl_regressions() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 15508).unwrap();
    let mem = MemoryDataset::new(15508);
    {
        let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        // 1. UNBOUND 三值 + 静态错
        ins(&mut *dt, &mut *mt, iri("urn:t:u1"), "urn:p:tk", plain("1"));
        ins(&mut *dt, &mut *mt, iri("urn:t:u2"), "urn:p:tk", plain("1"));
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:t:u2"),
            "urn:p:optv",
            lit("1", XSD_INT),
        );
        ins(&mut *dt, &mut *mt, iri("urn:t:u3"), "urn:p:tk", plain("1"));
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:t:u3"),
            "urn:p:optv",
            lit("2", XSD_INT),
        );
        // 2. BLOCKER-1: OPTIONAL 后接同变量 Join/LeftJoin 不得覆写上游绑定值
        ins(&mut *dt, &mut *mt, iri("urn:x1"), "urn:p:ba", iri("urn:a1"));
        ins(&mut *dt, &mut *mt, iri("urn:x1"), "urn:p:bq", plain("m"));
        ins(&mut *dt, &mut *mt, iri("urn:a1"), "urn:p:br", plain("m"));
        ins(&mut *dt, &mut *mt, iri("urn:x2"), "urn:p:ba", iri("urn:a2"));
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:x2"),
            "urn:p:bq",
            plain("left_val"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:a2"),
            "urn:p:br",
            plain("right_diff"),
        );
        ins(&mut *dt, &mut *mt, iri("urn:x3"), "urn:p:ba", iri("urn:a3"));
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:a3"),
            "urn:p:br",
            plain("from_r"),
        );
        // 3. BLOCKER-2: >1024 扇出仅在 chunk ci>=1 触发 0xD fallback；BLOCKER-3: 多波次 Raw/LeftJoinFallback/Decoded 混跑
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:fj1"),
            "urn:p:ftag",
            plain("fj"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:fj1"),
            "urn:p:flv",
            lit("1", XSD_INT),
        );
        for k in 2..1200i64 {
            ins(
                &mut *dt,
                &mut *mt,
                iri("urn:fj1"),
                "urn:p:flv",
                lit(&k.to_string(), XSD_INT),
            );
        }
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:fj1"),
            "urn:p:flv",
            lit("1.0e0", XSD_DBL),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:fj2"),
            "urn:p:ftag",
            plain("fj"),
        );
        for k in 0..4200i64 {
            let s = iri(&format!("urn:m:{k:04}"));
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:mt", plain("m"));
            let mv = if k < 1500 {
                lit("1.0", XSD_DBL)
            } else if k % 3 == 0 {
                lit("1", XSD_INT)
            } else {
                lit("5", XSD_INT)
            };
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:mv", mv);
            if k % 5 == 0 {
                ins(&mut *dt, &mut *mt, s, "urn:p:mopt", plain("opt"));
            }
        }
        // 4. BLOCKER-R2-1: 非末尾 LeftJoinRight 未匹配左行也必须受 post_filters 过滤
        for (s, a, qv, w) in [
            (iri("urn:r2_s1"), iri("urn:r2_a1"), Some("v1"), "w1"),
            (iri("urn:r2_s2"), iri("urn:r2_a2"), None, "w2"),
            (iri("urn:r2_s3"), bnode("r2_b1"), None, "w3"),
        ] {
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:r2a", a.clone());
            ins(&mut *dt, &mut *mt, s, "urn:p:r2r", plain(w));
            if let Some(v) = qv {
                ins(&mut *dt, &mut *mt, a, "urn:p:r2q", plain(v));
            }
        }
        dt.commit().unwrap();
        mt.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    for q in [
        "SELECT ?s WHERE { ?s <urn:p:tk> \"1\" OPTIONAL { ?s <urn:p:optv> ?v } FILTER(?v != 1) }",
        "SELECT ?s WHERE { ?s <urn:p:tk> \"1\" OPTIONAL { ?s <urn:p:optv> ?v } FILTER(!(?v = 1)) }",
        "SELECT ?s WHERE { ?s <urn:p:tk> \"1\" . FILTER(false && (1 / 0 = 1)) }",
        "SELECT ?x ?v WHERE { ?x <urn:p:ba> ?a OPTIONAL { ?x <urn:p:bq> ?v } ?a <urn:p:br> ?v }",
        "SELECT ?x ?v WHERE { ?x <urn:p:ba> ?a OPTIONAL { ?x <urn:p:bq> ?v } OPTIONAL { ?a <urn:p:br> ?v } }",
        "SELECT ?x ?lv WHERE { ?x <urn:p:ftag> \"fj\" OPTIONAL { ?x <urn:p:flv> ?lv . FILTER(?lv = 1) } }",
        "SELECT ?x ?lv WHERE { ?x <urn:p:mt> \"m\" OPTIONAL { ?x <urn:p:mv> ?lv . FILTER(?lv = 1) } }",
        "SELECT ?x ?mv WHERE { ?x <urn:p:mt> \"m\" ; <urn:p:mv> ?mv . FILTER(?mv = \"1.0\"^^<http://www.w3.org/2001/XMLSchema#double> || ?mv = 5) }",
    ] {
        assert_multiset_parity(&ds, &mem, q);
    }

    let cfg = ExecConfig::default();
    for (q, exp_n) in [
        ("SELECT ?s ?a ?v ?w WHERE { ?s <urn:p:r2a> ?a OPTIONAL { ?a <urn:p:r2q> ?v } FILTER(BOUND(?v) || ISBLANK(?a)) ?s <urn:p:r2r> ?w }", 2usize),
        ("SELECT ?s ?a ?v ?w WHERE { ?s <urn:p:r2a> ?a OPTIONAL { ?a <urn:p:r2q> ?v } FILTER(!BOUND(?v) && ISIRI(?a)) ?s <urn:p:r2r> ?w }", 1),
        ("SELECT ?s ?a ?v ?w WHERE { ?s <urn:p:r2a> ?a OPTIONAL { ?a <urn:p:r2_missing_pred> ?v } FILTER(BOUND(?v) || ISBLANK(?a)) ?s <urn:p:r2r> ?w }", 1),
    ] {
        assert_multiset_parity(&ds, &mem, q);
        assert_eq!(run_mem_select(&mem, q, &cfg).unwrap().len(), exp_n, "{q}");
    }

    for err_q in [
        "SELECT ?s WHERE { ?s <urn:p:tk> \"1\" . FILTER(false && (<urn:no_such_fn>(?s) = 1)) }",
        "SELECT ?s WHERE { ?s <urn:p:tk> \"1\" . FILTER(true || (<urn:no_such_fn>(?s) = 1)) }",
    ] {
        assert!(collect_disk_stream(ds.default_graph().unwrap(), err_q, &cfg).is_err());
        assert!(run_mem_select(&mem, err_q, &cfg).is_err());
    }

    // 5. >=4096 扇出 HashBuildLeftProbeRight 融入 VecInl + UNION LIMIT 100 + 笛卡尔积超时不 503
    assert_multiset_parity(&ds, &mem, "SELECT ?s ?mv ?mo WHERE { ?s <urn:p:mt> \"m\" ; <urn:p:mv> ?mv . OPTIONAL { ?s <urn:p:mopt> ?mo } }");
    let uq = "SELECT ?s ?v WHERE { { ?s <urn:p:mt> \"m\" ; <urn:p:mv> ?v } UNION { ?s <urn:p:r2a> ?v } }";
    let (_, lim_rows, _) = collect_disk_stream(
        ds.default_graph().unwrap(),
        &format!("{uq} LIMIT 100"),
        &cfg,
    )
    .unwrap();
    assert_eq!(lim_rows.len(), 100);
    let vs = vec!["s".into(), "v".into()];
    let all_set: std::collections::HashSet<_> =
        canon_rows(&vs, run_mem_select(&mem, uq, &cfg).unwrap())
            .into_iter()
            .collect();
    assert!(canon_rows(&vs, lim_rows)
        .iter()
        .all(|r| all_set.contains(r)));
    let pool = Arc::new(GlobalQueryMemoryPool::new(128 * 1024 * 1024));
    let _qh = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + std::time::Duration::from_millis(50),
        timeout_ms: 50,
        cancel: None,
        max_records: 50_000_000,
        memory_lease: pool.try_acquire_lease().unwrap(),
    });
    let cart_res = collect_disk_stream(
        ds.default_graph().unwrap(),
        "SELECT (COUNT(*) AS ?c) WHERE { ?a <urn:p:mv> ?x . ?b <urn:p:mv> ?y . ?c2 <urn:p:mv> ?z }",
        &cfg,
    );
    assert!(
        matches!(cart_res, Err(QueryError::ResourceLimit(_))),
        "{cart_res:?}"
    );
}
