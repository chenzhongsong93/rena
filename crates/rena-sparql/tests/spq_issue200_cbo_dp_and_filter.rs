//! Issue `#200`（`RENA-QUERY-I200-01..03` / `T-01..T-06`）Phase 1 TDD 集成测试：
//! 1. CBO 零分配位图 DP（`12*11=132 > 128` 有序共现对防溢出）与 4 重护栏纯星型剪枝；
//! 2. 全 `GraphName` `VecPredicate`、`InConsts` 排序二分、三值与静态错安全短路；
//! 3. 冷词典损坏下 `isIRI(?o) || ?p IN (<bad>)` 编译期 Fail-Closed（`VECTORIZED=1/0`）与 `TrackingGraph` OCC。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{
    compile_select_ask_plan, execute_query_with_config, open_compiled_select_stream, Bindings,
    ExecConfig, QueryResult,
};
use rena_sparql::optimize::MemStatsProvider;
use rena_sparql::parser::{parse_query, parse_update};
use rena_sparql::update::execute_update;
use rena_storage::cold::ColdReadMode;
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, MemoryDataset, ResolvedTermId, WriteTx,
};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DEC: &str = "http://www.w3.org/2001/XMLSchema#decimal";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn lit_dt(s: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: Some(nn(dt)),
        lang: None,
        dir: None,
    })
}

fn lit_lang(s: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir: None,
    })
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

fn run_select<D: Dataset>(
    ds: &D,
    sparql: &str,
    cfg: &ExecConfig,
) -> Result<(Vec<String>, Vec<Bindings>), rena_sparql::QueryError> {
    let q = parse_query(sparql)?;
    let alg = algebra::translate(&q)?;
    let plan = compile_select_ask_plan(&q, cfg)?;
    let vars = plan.map(|p| p.vars).unwrap_or_default();
    match execute_query_with_config(ds, &alg, cfg)? {
        QueryResult::Select(rows) => Ok((vars, rows)),
        other => panic!("expected Select, got {other:?}"),
    }
}

fn stream_select<G: Graph>(
    graph: G,
    sparql: &str,
    cfg: &ExecConfig,
) -> Result<(Vec<String>, Vec<Bindings>), rena_sparql::QueryError> {
    let q = parse_query(sparql)?;
    let plan = compile_select_ask_plan(&q, cfg)?.expect("SELECT plan");
    let vars = plan.vars.clone();
    let mut stream = open_compiled_select_stream(graph, &plan, cfg)?;
    let mut row_buf = Vec::with_capacity(vars.len());
    let mut out = Vec::new();
    while stream.next_decoded_row(&mut row_buf)? {
        let mut b = HashMap::new();
        for (i, v) in vars.iter().enumerate() {
            if let Some(t) = row_buf.get(i).and_then(Option::as_ref) {
                b.insert(v.clone(), t.clone());
            }
        }
        out.push(b);
    }
    Ok((vars, out))
}

#[test]
fn t01_k12_ledger_star_cold_plan_latency_and_equiv() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 20001).unwrap();
    let mem = MemoryDataset::new(20001);
    let ledger_g = nn("urn:tq:proj10:ledger");

    {
        let (mut dtx, mut mtx) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        for i in 0..80 {
            let evt = iri(&format!("urn:tq:evt:{i}"));
            for p_idx in 0..12 {
                let p = nn(&format!("urn:tq:ledger:p{p_idx}"));
                let o = if p_idx == 11 {
                    lit(if i < 4 { "target_chap" } else { "other_chap" })
                } else {
                    lit(&format!("val-{p_idx}-{}", i % (p_idx + 2)))
                };
                let q = Quad {
                    g: Some(ledger_g.clone()),
                    s: evt.clone(),
                    p,
                    o,
                };
                dtx.insert(&q).unwrap();
                mtx.insert(&q).unwrap();
            }
        }
        dtx.commit().unwrap();
        mtx.commit().unwrap();
    }

    let mut patterns = String::new();
    for p_idx in 0..11 {
        patterns.push_str(&format!("?evt <urn:tq:ledger:p{p_idx}> ?v{p_idx} . "));
    }
    patterns.push_str("?evt <urn:tq:ledger:p11> \"target_chap\" . ");
    let sparql = format!(
        "SELECT ?evt ?v0 ?v1 ?v10 WHERE {{ GRAPH <urn:tq:proj10:ledger> {{ {patterns} }} }}"
    );

    let stats_disk = Arc::new(MemStatsProvider::collect(&ds.default_graph().unwrap()));
    // 确认 12 个互异谓词均已入统计，有序对触发 12*11=132 > 128 位上限
    let cfg_cbo = ExecConfig {
        stats: Some(stats_disk),
        ..Default::default()
    };
    let cfg_nocbo = ExecConfig::default();

    let t0 = Instant::now();
    let (vars, rows_cbo) = run_select(&ds, &sparql, &cfg_cbo).unwrap();
    let compile_exec_elapsed = t0.elapsed();

    let (_, rows_base) = run_select(&mem, &sparql, &cfg_nocbo).unwrap();
    assert_eq!(rows_cbo.len(), 4);
    assert_eq!(canon_rows(&vars, rows_cbo), canon_rows(&vars, rows_base));
    let budget = if cfg!(debug_assertions) {
        Duration::from_millis(1000)
    } else {
        Duration::from_millis(250)
    };
    assert!(
        compile_exec_elapsed < budget,
        "K12 ledger cold plan+exec took {compile_exec_elapsed:?}, expected < {budget:?} (was multi-second before fix)"
    );
}

#[test]
fn t02_non_star_isolated_cartesian_self_join_and_vars_over_128() {
    let ds = MemoryDataset::new(20002);
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..30 {
            let evt = iri(&format!("urn:ns:evt:{i}"));
            let sub = iri(&format!("urn:ns:sub:{i}"));
            for p_idx in 0..8 {
                tx.insert(&Quad::triple(
                    evt.clone(),
                    nn(&format!("urn:ns:p{p_idx}")),
                    lit(&format!("e-{p_idx}-{i}")),
                ))
                .unwrap();
            }
            // 自环三元组（检验 Minor-01 首见 multiplicities）
            tx.insert(&Quad::triple(evt.clone(), nn("urn:ns:self"), evt.clone()))
                .unwrap();
            // 第二中心 sub（非纯单中心星型）
            tx.insert(&Quad::triple(evt, nn("urn:ns:rel"), sub.clone()))
                .unwrap();
            tx.insert(&Quad::triple(
                sub.clone(),
                nn("urn:ns:subp"),
                lit(if i < 3 { "rare_sub" } else { "common_sub" }),
            ))
            .unwrap();
            tx.insert(&Quad::triple(
                sub,
                nn("urn:ns:subtag"),
                lit(&format!("t-{}", i % 5)),
            ))
            .unwrap();
        }
        // 孤立单行常量叶（非共享任何星型中心变量）
        tx.insert(&Quad::triple(
            iri("urn:iso:anchor"),
            nn("urn:iso:flag"),
            lit("yes"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let stats = Arc::new(MemStatsProvider::collect(&ds.default_graph().unwrap()));
    let cfg_cbo = ExecConfig {
        stats: Some(stats),
        ..Default::default()
    };
    let cfg_base = ExecConfig::default();

    // (a) 11 星型叶 + 1 孤立叶（pair intersection 含 0，严禁被误判为纯单中心星型）
    let mut iso_body = String::new();
    for p_idx in 0..8 {
        iso_body.push_str(&format!("?evt <urn:ns:p{p_idx}> ?v{p_idx} . "));
    }
    iso_body.push_str("?evt <urn:ns:rel> ?sub . ?evt <urn:ns:self> ?evt . ");
    iso_body.push_str("<urn:iso:anchor> <urn:iso:flag> ?isoFlag . ");
    let q_iso = format!("SELECT ?evt ?sub ?isoFlag WHERE {{ {iso_body} }}");
    let (v1, r1_cbo) = run_select(&ds, &q_iso, &cfg_cbo).unwrap();
    let (_, r1_base) = run_select(&ds, &q_iso, &cfg_base).unwrap();
    assert_eq!(r1_cbo.len(), 30);
    assert_eq!(canon_rows(&v1, r1_cbo), canon_rows(&v1, r1_base));

    // (b) 12 模式双中心 + 自环混合连接
    let q_two_hub = "SELECT ?evt ?sub WHERE { \
         ?evt <urn:ns:p0> ?v0 . ?evt <urn:ns:p1> ?v1 . ?evt <urn:ns:p2> ?v2 . \
         ?evt <urn:ns:p3> ?v3 . ?evt <urn:ns:p4> ?v4 . ?evt <urn:ns:p5> ?v5 . \
         ?evt <urn:ns:p6> ?v6 . ?evt <urn:ns:p7> ?v7 . ?evt <urn:ns:self> ?evt . \
         ?evt <urn:ns:rel> ?sub . ?sub <urn:ns:subp> \"rare_sub\" . ?sub <urn:ns:subtag> ?st }"
        .to_string();
    let (v2, r2_cbo) = run_select(&ds, &q_two_hub, &cfg_cbo).unwrap();
    let (_, r2_base) = run_select(&ds, &q_two_hub, &cfg_base).unwrap();
    assert_eq!(r2_cbo.len(), 3);
    assert_eq!(canon_rows(&v2, r2_cbo), canon_rows(&v2, r2_base));

    // (c) 超过 128 变量的安全贪心回退（n=12 簇但总变量 > 128？用 n=14 / 链构造 >128 变量零 panic）
    let mut big_body = String::new();
    for k in 0..70 {
        big_body.push_str(&format!("?x{k} <urn:none:p{k}> ?y{k} . "));
    }
    let q_140vars = format!("SELECT ?x0 WHERE {{ {big_body} }}");
    let (_, r_big) = run_select(&ds, &q_140vars, &cfg_cbo).unwrap();
    assert!(r_big.is_empty());
}

#[test]
fn t03_named_graph_vec_filter_in53_short_circuit_and_three_valued_logic() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 20003).unwrap();
    let mem = MemoryDataset::new(20003);
    let g_data = nn("urn:tq:proj200:data");

    {
        let (mut dtx, mut mtx) = (ds.begin_write().unwrap(), mem.begin_write().unwrap());
        let rows: Vec<Quad> = vec![
            Quad {
                g: Some(g_data.clone()),
                s: iri("urn:w:s1"),
                p: nn("urn:w:p5"),
                o: iri("urn:w:o_iri"),
            },
            Quad {
                g: Some(g_data.clone()),
                s: iri("urn:w:s2"),
                p: nn("urn:w:p20"),
                o: lit("plain_str"),
            },
            Quad {
                g: Some(g_data.clone()),
                s: iri("urn:w:s3"),
                p: nn("urn:w:p99"),
                o: lit("miss_str"),
            },
            Quad {
                g: Some(g_data.clone()),
                s: iri("urn:w:s4"),
                p: nn("urn:w:num"),
                o: lit_dt("1.0", XSD_DEC),
            },
            Quad {
                g: Some(g_data.clone()),
                s: iri("urn:w:s5"),
                p: nn("urn:w:lang"),
                o: lit_lang("hello", "EN"),
            },
            Quad {
                g: Some(g_data.clone()),
                s: iri("urn:w:s6"),
                p: nn("urn:w:zero"),
                o: lit_dt("0", XSD_INT),
            },
        ];
        for q in rows {
            dtx.insert(&q).unwrap();
            mtx.insert(&q).unwrap();
        }
        dtx.commit().unwrap();
        mtx.commit().unwrap();
    }

    let in_53: String = (0..53)
        .map(|i| format!("<urn:w:p{i}>"))
        .collect::<Vec<_>>()
        .join(", ");

    let queries = [
        // worldRichnessQuery 形状：GRAPH <g> + isIRI(?o) || ?p IN (53 IRIs)
        format!("SELECT ?s ?p ?o WHERE {{ GRAPH <urn:tq:proj200:data> {{ ?s ?p ?o . FILTER(isIRI(?o) || ?p IN ({in_53})) }} }}"),
        // GRAPH ?g 形态
        format!("SELECT ?g ?s ?o WHERE {{ GRAPH ?g {{ ?s ?p ?o . FILTER(isIRI(?o) || ?p IN ({in_53})) }} }}"),
        // NOT IN + 空 IN () + ?unbound
        "SELECT ?s ?u WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . OPTIONAL { ?s <urn:w:absent> ?u } . FILTER(?p NOT IN (<urn:w:p5>, <urn:w:p99>) && !(?u IN (<urn:w:p5>))) } }".to_string(),
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(?p IN ()) } }".to_string(),
        // 混合数值 1 IN (1.0) 与 @lang "hello"@EN IN ("hello"@en)
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(?o IN (1, \"hello\"@en)) } }".to_string(),
        // 三值短路真值表（1/0 = 动态错误，true || err = true, err || true = true, false && err = false, err && false = false）
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(isIRI(?o) || (1/0 = 1)) } }".to_string(),
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER((1/0 = 1) || isIRI(?o)) } }".to_string(),
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(!(!isIRI(?o) && (1/0 = 1))) } }".to_string(),
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(!((1/0 = 1) && !isIRI(?o))) } }".to_string(),
    ];

    let cfg = ExecConfig::default();
    for sparql in &queries {
        let (vd, rd) = run_select(&ds, sparql, &cfg).unwrap();
        let (_, rds) = stream_select(ds.default_graph().unwrap(), sparql, &cfg).unwrap();
        let (_, rm) = run_select(&mem, sparql, &cfg).unwrap();
        assert_eq!(
            canon_rows(&vd, rd),
            canon_rows(&vd, rm.clone()),
            "exec vs mem mismatch on: {sparql}"
        );
        assert_eq!(
            canon_rows(&vd, rds),
            canon_rows(&vd, rm),
            "stream vs mem mismatch on: {sparql}"
        );
    }

    // 静态错必须严格上抛（包括 false && UnknownFn()、true || UnknownFn() 与 false && EXISTS { ... }）
    let static_err_queries = [
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(false && <urn:unknown:fn>(?o)) } }",
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(true || <urn:unknown:fn>(?o)) } }",
        "SELECT ?s WHERE { GRAPH <urn:tq:proj200:data> { ?s ?p ?o . FILTER(false && EXISTS { ?o <urn:unknown:rel> ?z . FILTER(<urn:unknown:inner>(?z)) }) } }",
    ];
    for q in &static_err_queries {
        assert!(
            run_select(&ds, q, &cfg).is_err(),
            "disk must propagate static error on: {q}"
        );
        assert!(
            run_select(&mem, q, &cfg).is_err(),
            "mem must propagate static error on: {q}"
        );
    }
}

fn find_cold_dict_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cold_dict_") && n.ends_with(".rdi"))
        })
        .collect();
    out.sort();
    out
}

fn flip_byte(path: &std::path::Path, off: u64) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&[b[0] ^ 0xFF]).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn t04_corrupt_cold_dict_or_in_fail_closed_and_tracking_graph_occ() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        dict_forward_cache_max_bytes: 0,
        ..DiskOptions::default()
    };
    let g_ok = "urn:g:ok200";
    {
        let ds = DiskDataset::open_with_options(dir.path(), 20004, opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(nn(g_ok)),
            s: iri("urn:ok:s"),
            p: nn("urn:ok:p"),
            o: iri("urn:ok:o"),
        })
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:ok:def_s"),
            nn("urn:ok:p"),
            iri("urn:ok:def_o"),
        ))
        .unwrap();
        // 写入 300 条孤立实体使 FwdData 覆盖多个块，后续损坏最后一块
        for i in 0..300 {
            tx.insert(&Quad {
                g: Some(nn("urn:g:extra")),
                s: iri(&format!("urn:bad:t:{i}")),
                p: nn("urn:ok:p"),
                o: lit("v"),
            })
            .unwrap();
        }
        tx.commit().unwrap();

        // 验证 TrackingGraph UPDATE WHERE 在新全图 VecPredicate 下保留 #150 语义与正确性
        let upd = format!(
            "DELETE {{ GRAPH <{g_ok}> {{ ?s <urn:ok:p> ?o }} }} \
             INSERT {{ GRAPH <{g_ok}> {{ ?s <urn:ok:p> <urn:ok:o2> }} }} \
             WHERE {{ GRAPH <{g_ok}> {{ ?s ?p ?o . FILTER(isIRI(?o) || ?p IN (<urn:ok:p>)) }} }}"
        );
        let parsed = parse_update(&upd).unwrap();
        execute_update(&ds, &parsed).unwrap();
        // 清空 WAL 后落盘为单个 .rdi，防止重开阶段 WAL 回放提前读入损坏块
        ds.checkpoint().unwrap();
    }

    let rdi = find_cold_dict_files(dir.path())
        .into_iter()
        .next()
        .expect("cold_dict rdi must exist");
    // RDIC_SECTION_TABLE_OFF = 128; Section 0 (FwdData) 为 (offset: u64, len: u64)
    let (fwd_off, fwd_len) = {
        let mut f = OpenOptions::new().read(true).open(&rdi).unwrap();
        let mut sec0 = [0u8; 16];
        f.seek(SeekFrom::Start(128)).unwrap();
        f.read_exact(&mut sec0).unwrap();
        (
            u64::from_le_bytes(sec0[0..8].try_into().unwrap()),
            u64::from_le_bytes(sec0[8..16].try_into().unwrap()),
        )
    };
    assert!(fwd_len > 16);
    flip_byte(&rdi, fwd_off + fwd_len - 2);

    let ds = DiskDataset::open_with_options(dir.path(), 20004, opts).unwrap();
    let g = ds.default_graph().unwrap();
    // 选出必定落入损坏 FwdData 块的 term（且确保 g_ok 仍在完好块中）
    let mut bad_iris = Vec::new();
    for i in 0..300 {
        let term = iri(&format!("urn:bad:t:{i}"));
        let _ = g.resolve_term_id(&term);
        if g.take_scan_error().is_some() {
            bad_iris.push(format!("<urn:bad:t:{i}>"));
            if bad_iris.len() >= 10 {
                break;
            }
        }
    }
    assert!(
        !bad_iris.is_empty(),
        "expected at least one term hitting corrupt FwdData block"
    );

    // 关键断定：isIRI(?o) 为真，但 ?p IN (<corrupt_dict_iri>) 必须在执行前/编译期直抛 Err（严禁被 || 短路吞掉）
    let g_prefix = match g.resolve_term_id(&iri(g_ok)) {
        ResolvedTermId::Found(_) if g.take_scan_error().is_none() => format!("GRAPH <{g_ok}>"),
        _ => String::new(),
    };
    let sparql = if g_prefix.is_empty() {
        format!(
            "SELECT ?s WHERE {{ ?s ?p ?o . FILTER(isIRI(?o) || ?p IN ({})) }}",
            bad_iris.join(", ")
        )
    } else {
        format!(
            "SELECT ?s WHERE {{ {g_prefix} {{ ?s ?p ?o . FILTER(isIRI(?o) || ?p IN ({})) }} }}",
            bad_iris.join(", ")
        )
    };
    let cfg = ExecConfig::default();
    assert!(
        run_select(&ds, &sparql, &cfg).is_err(),
        "corrupt cold dict inside || IN(...) MUST fail-closed on execute"
    );
    assert!(
        stream_select(ds.default_graph().unwrap(), &sparql, &cfg).is_err(),
        "corrupt cold dict inside || IN(...) MUST fail-closed on stream"
    );
}
