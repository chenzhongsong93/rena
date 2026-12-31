//! Issue `#155` `VecFilter` 与 `VecInlStream` 集成回归（`T009` / 7 格式等价 / 冷盘篡改）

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
use rena_sparql::results::{
    to_select_csv, to_select_json_string_compact, to_select_json_string_pretty, to_select_tsv,
    to_select_xml, SelectRowWriter, SelectTextFormat,
};
use rena_sparql::results_bin::{encode_select_bin, SelectBinStreamEncoder, DEFAULT_ROW_GROUP_SIZE};
use rena_storage::cold::format::{read_and_validate_rcic_meta, SectionKind};
use rena_storage::cold::region::ColdRegion;
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DEC: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_DBL: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_BOOL: &str = "http://www.w3.org/2001/XMLSchema#boolean";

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

fn find_checkpoint_rci(dir: &std::path::Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cold_ix_c") && n.ends_with(".rci"))
        })
        .expect("checkpoint .rci")
}

#[test]
fn t009_vec_filter_predicates_cross_type_nan_bool_and_in() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 15501).unwrap();
    let mem = MemoryDataset::new(15501);
    {
        let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        for i in -10..=50i64 {
            let s = iri(&format!("urn:f:s:{i}"));
            ins(
                &mut *dt,
                &mut *mt,
                s.clone(),
                "urn:p:v",
                lit(&i.to_string(), XSD_INT),
            );
            ins(
                &mut *dt,
                &mut *mt,
                s,
                "urn:p:v2",
                lit(&((i / 2) * 2).to_string(), XSD_INT),
            );
        }
        let samples = [
            lit("10.0", XSD_DEC),
            lit("-5.5", XSD_DEC),
            lit("10.50", XSD_DEC),
            lit("-0.0", XSD_DBL),
            lit("NaN", XSD_DBL),
            lit("INF", XSD_DBL),
            lit("10.0", XSD_DBL),
            plain("10"),
            plain("alpha"),
            lang_lit("chat", "en"),
            lang_lit("chat", "EN"),
            lit("true", XSD_BOOL),
            iri("urn:k1"),
            iri("urn:k3"),
            tt(iri("urn:ts"), "urn:tp", lit("1", XSD_INT)),
        ];
        for (idx, o) in samples.into_iter().enumerate() {
            let s = if idx % 3 == 0 {
                bnode(&format!("b{idx}"))
            } else {
                iri(&format!("urn:f:m:{idx}"))
            };
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:v", o.clone());
            ins(&mut *dt, &mut *mt, s, "urn:p:v2", o);
        }
        dt.commit().unwrap();
        mt.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    for q in [
        "SELECT ?s ?v WHERE { ?s <urn:p:v> ?v . FILTER(?v >= 10 && ?v < 30) }",
        "SELECT ?s ?v WHERE { ?s <urn:p:v> ?v . FILTER(?v = 0 || ?v < 0) }",
        "SELECT ?s ?v WHERE { ?s <urn:p:v> ?v . FILTER(BOUND(?v) && isIRI(?s) && !isBlank(?s) && isLiteral(?v)) }",
        "SELECT ?s ?v WHERE { ?s <urn:p:v> ?v . FILTER(isTriple(?v) || ?v IN (<urn:k1>, <urn:k3>, 10, \"chat\"@en)) }",
        "SELECT ?s ?v ?v2 WHERE { ?s <urn:p:v> ?v ; <urn:p:v2> ?v2 . FILTER((?v = ?v2) || (?v != 999 && isIRI(?s))) }",
    ] {
        assert_multiset_parity(&ds, &mem, q);
    }
}

#[test]
fn t009_vec_inl_fusion_lang_self_join_fanout_limit_guard_and_pool() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 15502).unwrap();
    let mem = MemoryDataset::new(15502);
    {
        let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        for i in 0..120i64 {
            let s = iri(&format!("urn:i:s:{i:03}"));
            ins(&mut *dt, &mut *mt, s.clone(), "urn:p:type", iri("urn:Item"));
            ins(
                &mut *dt,
                &mut *mt,
                s.clone(),
                "urn:p:val",
                lit(&i.to_string(), XSD_INT),
            );
            if i % 2 == 0 {
                let ov = if i % 4 == 0 {
                    plain("drop")
                } else {
                    iri(&format!("urn:opt:{i}"))
                };
                ins(&mut *dt, &mut *mt, s, "urn:p:opt", ov);
            }
        }
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:la1"),
            "urn:p:lbl",
            lang_lit("bonjour", "fr"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:la2"),
            "urn:p:lbl",
            lang_lit("other", "fr"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:lb1"),
            "urn:p:lbl2",
            lang_lit("bonjour", "FR"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:same"),
            "urn:p:self",
            iri("urn:same"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:diff1"),
            "urn:p:self",
            iri("urn:diff2"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:hub"),
            "urn:p:hubtag",
            plain("h"),
        );
        for j in 0..2500usize {
            let e = iri(&format!("urn:e:{j:04}"));
            ins(&mut *dt, &mut *mt, iri("urn:hub"), "urn:p:edge", e.clone());
            ins(
                &mut *dt,
                &mut *mt,
                e,
                "urn:p:etag",
                lit(&j.to_string(), XSD_INT),
            );
        }
        dt.commit().unwrap();
        mt.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    {
        let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:i:hot"),
            "urn:p:type",
            iri("urn:Item"),
        );
        ins(
            &mut *dt,
            &mut *mt,
            iri("urn:i:hot"),
            "urn:p:val",
            lit("150", XSD_INT),
        );
        dt.commit().unwrap();
        mt.commit().unwrap();
    }

    for q in [
        "SELECT ?s ?v ?o WHERE { ?s <urn:p:type> <urn:Item> ; <urn:p:val> ?v . FILTER(?v >= 20 && ?v < 200) OPTIONAL { ?s <urn:p:opt> ?o . FILTER(?o != \"drop\") } }",
        "SELECT ?a WHERE { ?a <urn:p:lbl> \"bonjour\"@FR }",
        "SELECT ?a ?b ?l WHERE { ?a <urn:p:lbl> ?l . ?b <urn:p:lbl2> ?l }",
        "SELECT ?x WHERE { ?x <urn:p:self> ?x }",
        "SELECT ?h ?e WHERE { ?h <urn:p:hubtag> \"h\" . ?h <urn:p:edge> ?e }",
    ] {
        assert_multiset_parity(&ds, &mem, q);
    }

    for lim_q in [
        "SELECT ?e WHERE { <urn:hub> <urn:p:edge> ?e } LIMIT 600",
        "SELECT ?e ?t WHERE { <urn:hub> <urn:p:edge> ?e . OPTIONAL { ?e <urn:p:etag> ?t } } LIMIT 600",
    ] {
        let _qh = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 700,
            memory_lease: None,
        });
        let (_, rows, seen) = collect_disk_stream(ds.default_graph().unwrap(), lim_q, &ExecConfig::default()).unwrap();
        assert_eq!(rows.len(), 600);
        assert!(seen <= 700, "VecInl LIMIT 600 violated max_records budget: seen={seen}");
    }
    {
        let _qh = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 1300,
            memory_lease: None,
        });
        let (_, rows, seen) = collect_disk_stream(
            ds.default_graph().unwrap(),
            "SELECT ?h ?e WHERE { ?h <urn:p:hubtag> \"h\" . ?h <urn:p:edge> ?e } LIMIT 600",
            &ExecConfig::default(),
        )
        .unwrap();
        assert_eq!(rows.len(), 600);
        assert!(
            seen <= 1300,
            "HashJoin LIMIT 600 violated max_records budget: seen={seen}"
        );
    }

    let tight_pool = Arc::new(GlobalQueryMemoryPool::new(8 * 1024 * 1024));
    {
        let lease = tight_pool.try_acquire_lease().unwrap().unwrap();
        let _qh = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 100_000,
            memory_lease: Some(lease),
        });
        assert_multiset_parity(
            &ds,
            &mem,
            "SELECT ?h ?e WHERE { ?h <urn:p:hubtag> \"h\" . ?h <urn:p:edge> ?e }",
        );
    }
    assert_eq!(tight_pool.used_bytes(), 0);

    let oom_pool = Arc::new(GlobalQueryMemoryPool::new(4096));
    {
        let lease = oom_pool.try_acquire_lease().unwrap().unwrap();
        let _qh = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 100_000,
            memory_lease: Some(lease),
        });
        let res = collect_disk_stream(
            ds.default_graph().unwrap(),
            "SELECT ?h ?e WHERE { ?h <urn:p:hubtag> \"h\" . ?h <urn:p:edge> ?e } ORDER BY DESC(?e)",
            &ExecConfig::default(),
        );
        assert!(
            matches!(res, Err(QueryError::GlobalMemoryExhausted(_))),
            "expected GlobalMemoryExhausted, got {res:?}"
        );
    }
    assert_eq!(oom_pool.used_bytes(), 0);
}

#[test]
fn t009_snapshot_root_lease_cold_crc_tamper_and_seven_formats() {
    {
        let dir = tempfile::tempdir().unwrap();
        let d = DiskDataset::open_with_read_root_tracking(dir.path(), 15503).unwrap();
        {
            let mut tx = d.begin_write().unwrap();
            tx.insert(&Quad::triple(iri("urn:r1"), nn("urn:p"), lit("1", XSD_INT)))
                .unwrap();
            tx.insert(&Quad::triple(iri("urn:r1"), nn("urn:q"), iri("urn:v1")))
                .unwrap();
            tx.commit().unwrap();
        }
        let q = parse_query("SELECT ?s ?o WHERE { ?s <urn:p> ?p . ?s <urn:q> ?o }").unwrap();
        let plan = compile_select_ask_plan(&q, &ExecConfig::default())
            .unwrap()
            .unwrap();
        let mut stream =
            open_compiled_select_stream(d.default_graph().unwrap(), &plan, &ExecConfig::default())
                .unwrap();
        let mut buf = Vec::new();
        assert!(stream.next_decoded_row(&mut buf).unwrap());
        {
            let mut tx = d.begin_write().unwrap();
            tx.insert(&Quad::triple(iri("urn:r2"), nn("urn:p"), lit("2", XSD_INT)))
                .unwrap();
            tx.commit().unwrap();
        }
        assert!(d.read_root_cohort().unwrap().root_count() >= 2);
        drop(stream);
        let cohort = d.read_root_cohort().unwrap();
        assert_eq!(cohort.root_count(), 1);
        assert!(cohort.actual_arc_retirements() > 0);
    }

    {
        let dir = tempfile::tempdir().unwrap();
        {
            let ds = DiskDataset::open(dir.path(), 15504).unwrap();
            let mut tx = ds.begin_write().unwrap();
            for i in 0..3200i64 {
                tx.insert(&Quad::triple(
                    iri(&format!("urn:c:s:{i:04}")),
                    nn("urn:p:big"),
                    lit(&i.to_string(), XSD_INT),
                ))
                .unwrap();
            }
            tx.commit().unwrap();
            ds.checkpoint().unwrap();
        }
        let rci = find_checkpoint_rci(dir.path());
        let reg = ColdRegion::open(&rci, ColdReadMode::InMemory, 0).unwrap();
        let meta = read_and_validate_rcic_meta(&reg).unwrap();
        drop(reg);
        let mut bytes = std::fs::read(&rci).unwrap();
        let sec = &meta.sections[SectionKind::Pos as usize];
        assert!(sec.block_count >= 1);
        let dir_ent =
            sec.dir_off as usize + ((sec.block_count - 1) as usize) * SectionKind::Pos.entry_size();
        let byte_off =
            u64::from_le_bytes(bytes[dir_ent + 24..dir_ent + 32].try_into().unwrap()) as usize;
        bytes[byte_off + 2] ^= 0x5A;
        std::fs::write(&rci, &bytes).unwrap();

        let ds = DiskDataset::open(dir.path(), 15504).unwrap();
        let q = parse_query("SELECT ?s ?o WHERE { ?s <urn:p:big> ?o }").unwrap();
        let plan = compile_select_ask_plan(&q, &ExecConfig::default())
            .unwrap()
            .unwrap();
        let mut stream =
            open_compiled_select_stream(ds.default_graph().unwrap(), &plan, &ExecConfig::default())
                .unwrap();
        let mut buf = Vec::new();
        let mut err_seen = None;
        loop {
            match stream.next_decoded_row(&mut buf) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    err_seen = Some(e);
                    break;
                }
            }
        }
        assert!(
            matches!(err_seen, Some(QueryError::Storage(_))),
            "expected Storage fail-closed error, got {err_seen:?}"
        );
    }

    {
        let dir = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(dir.path(), 15505).unwrap();
        let mem = MemoryDataset::new(15505);
        {
            let (mut dt, mut mt) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
            ins(
                &mut *dt,
                &mut *mt,
                iri("urn:s1"),
                "urn:p",
                lang_lit("hi", "EN"),
            );
            ins(
                &mut *dt,
                &mut *mt,
                iri("urn:s1"),
                "urn:opt",
                tt(iri("urn:a"), "urn:b", plain("x")),
            );
            ins(
                &mut *dt,
                &mut *mt,
                iri("urn:s2"),
                "urn:p",
                lit("42", XSD_INT),
            );
            dt.commit().unwrap();
            mt.commit().unwrap();
        }
        ds.checkpoint().unwrap();
        let sparql =
            "SELECT ?s ?v ?o WHERE { ?s <urn:p> ?v OPTIONAL { ?s <urn:opt> ?o } } ORDER BY ?s";
        let cfg = ExecConfig::default();
        let plan = compile_select_ask_plan(&parse_query(sparql).unwrap(), &cfg)
            .unwrap()
            .unwrap();
        let expected = run_mem_select(&mem, sparql, &cfg).unwrap();
        let mut stream =
            open_compiled_select_stream(ds.default_graph().unwrap(), &plan, &cfg).unwrap();
        let mut slices = Vec::new();
        let mut buf = Vec::new();
        while stream.next_decoded_row(&mut buf).unwrap() {
            slices.push(buf.clone());
        }
        for fmt in [
            SelectTextFormat::JsonPretty,
            SelectTextFormat::JsonCompact,
            SelectTextFormat::Xml,
            SelectTextFormat::Csv,
            SelectTextFormat::Tsv,
        ] {
            let mut out = Vec::new();
            let mut w = SelectRowWriter::new(fmt, plan.vars.clone());
            w.write_header(&mut out).unwrap();
            for row in &slices {
                w.write_row_slice(&mut out, row).unwrap();
            }
            w.write_footer(&mut out).unwrap();
            let ref_str = match fmt {
                SelectTextFormat::JsonPretty => to_select_json_string_pretty(&plan.vars, &expected),
                SelectTextFormat::JsonCompact => {
                    to_select_json_string_compact(&plan.vars, &expected)
                }
                SelectTextFormat::Xml => to_select_xml(&plan.vars, &expected),
                SelectTextFormat::Csv => to_select_csv(&plan.vars, &expected),
                SelectTextFormat::Tsv => to_select_tsv(&plan.vars, &expected),
            };
            assert_eq!(
                String::from_utf8(out).unwrap(),
                ref_str,
                "format {fmt:?} mismatch"
            );
        }
        for rg in [DEFAULT_ROW_GROUP_SIZE, 1usize] {
            let mut got = Vec::new();
            let mut enc = SelectBinStreamEncoder::new(&plan.vars, rg);
            enc.write_header(&mut got).unwrap();
            for row in &slices {
                enc.push_row_slice(&mut got, row).unwrap();
            }
            enc.finish(&mut got).unwrap();
            if rg == DEFAULT_ROW_GROUP_SIZE {
                assert_eq!(got, encode_select_bin(&plan.vars, &expected));
            } else {
                let mut ref_rg1 = Vec::new();
                let mut ref_enc = SelectBinStreamEncoder::new(&plan.vars, 1);
                ref_enc.write_header(&mut ref_rg1).unwrap();
                for r in &expected {
                    ref_enc.push_row(&mut ref_rg1, r).unwrap();
                }
                ref_enc.finish(&mut ref_rg1).unwrap();
                assert_eq!(got, ref_rg1);
            }
        }
    }
}
