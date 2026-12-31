//! Issue `#211` `VecInlStream` 单 morsel 快路径、高过滤并发等价性与取消检查回归。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::guard::{set_query_guard, QueryGuard};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{execute_query_with_config, Bindings, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, WriteTx};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INT)),
        lang: None,
        dir: None,
    })
}

fn canonical_rows(rows: &[Bindings]) -> Vec<BTreeMap<String, String>> {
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

#[test]
fn t6_vec_inl_high_filter_single_vs_mem_parity_and_cancel() {
    let dir = tempdir().unwrap();
    let ds = Arc::new(DiskDataset::open(dir.path(), 21106).unwrap());
    let mem = MemoryDataset::new(21106);
    let g = NamedNode::new("urn:g:test");
    let mut dt = ds.begin_write().unwrap();
    let mut mt = mem.begin_write().unwrap();
    // > 4096 rows triggers VecInlStream non-small path.
    for i in 0..4500i64 {
        let s = iri(&format!("urn:e:{i:05}"));
        let q1 = Quad {
            g: Some(g.clone()),
            s: s.clone(),
            p: NamedNode::new("urn:p:kind"),
            o: iri("urn:Kind"),
        };
        let q2 = Quad {
            g: Some(g.clone()),
            s: s.clone(),
            p: NamedNode::new("urn:p:score"),
            o: int_lit(i),
        };
        dt.insert(&q1).unwrap();
        mt.insert(&q1).unwrap();
        dt.insert(&q2).unwrap();
        mt.insert(&q2).unwrap();
        if i % 3 == 0 {
            let q3 = Quad {
                g: Some(g.clone()),
                s,
                p: NamedNode::new("urn:p:tag"),
                o: iri(&format!("urn:tag:{}", i % 7)),
            };
            dt.insert(&q3).unwrap();
            mt.insert(&q3).unwrap();
        }
    }
    dt.commit().unwrap();
    mt.commit().unwrap();
    ds.checkpoint().unwrap();

    let sparql = r#"
        SELECT ?s ?score ?tag WHERE {
            GRAPH <urn:g:test> {
                ?s <urn:p:kind> <urn:Kind> ;
                   <urn:p:score> ?score .
                FILTER(?score >= 4490)
                OPTIONAL { ?s <urn:p:tag> ?tag . }
            }
        }
    "#;
    let alg = Arc::new(algebra::translate(&parse_query(sparql).unwrap()).unwrap());
    let cfg = ExecConfig::default();

    let rows_fast = match execute_query_with_config(ds.as_ref(), &alg, &cfg).unwrap() {
        QueryResult::Select(rows) => canonical_rows(&rows),
        other => panic!("expected SELECT, got {other:?}"),
    };
    let rows_mem = match execute_query_with_config(&mem, &alg, &cfg).unwrap() {
        QueryResult::Select(rows) => canonical_rows(&rows),
        other => panic!("expected SELECT, got {other:?}"),
    };
    assert_eq!(rows_fast.len(), 10);
    assert_eq!(rows_fast, rows_mem);

    // 1) LIMIT 100 triggers limit_hint <= 512 -> single-morsel SingleWaveScratch path.
    let sparql_lim = format!("{sparql}\nLIMIT 100");
    let alg_lim = algebra::translate(&parse_query(&sparql_lim).unwrap()).unwrap();
    let rows_lim = match execute_query_with_config(ds.as_ref(), &alg_lim, &cfg).unwrap() {
        QueryResult::Select(rows) => canonical_rows(&rows),
        other => panic!("expected SELECT, got {other:?}"),
    };
    assert_eq!(rows_lim, rows_mem);

    // 2) 12 concurrent threads saturate 8-worker MorselPool -> !has_idle_permits() path.
    let handles: Vec<_> = (0..12)
        .map(|_| {
            let ds_c = Arc::clone(&ds);
            let alg_c = Arc::clone(&alg);
            let exp = rows_mem.clone();
            thread::spawn(move || {
                let got =
                    match execute_query_with_config(ds_c.as_ref(), &alg_c, &ExecConfig::default())
                        .unwrap()
                    {
                        QueryResult::Select(rows) => canonical_rows(&rows),
                        other => panic!("expected SELECT, got {other:?}"),
                    };
                assert_eq!(got, exp);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    // 3) Cancel guard must abort cleanly.
    let _qh = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(10),
        timeout_ms: 10_000,
        cancel: Some(Arc::new(AtomicBool::new(true))),
        max_records: 100_000,
        memory_lease: None,
    });
    let cancelled = execute_query_with_config(ds.as_ref(), &alg, &cfg);
    assert!(cancelled.is_err(), "cancelled query must abort cleanly");
}
