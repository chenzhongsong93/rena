//! Issue `#195`（`RENA-QUERY-I195-03`）`SelectRowStream` / `AdaptiveSelectBatch` /
//! `Slice` / `Project` / `OrderBy` / `TopK` / `VecSort` / `VecInl` 批量延迟解码 TDD 测试。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{set_query_guard, QueryGuard};
use rena_sparql::exec::physical::WallInstant;
use rena_sparql::exec::{
    compile_select_ask_plan, execute_compiled_select_ask, open_compiled_select_stream, Bindings,
    ExecConfig, QueryResult,
};
use rena_sparql::parser::parse_query;
use rena_sparql::results::{
    to_select_csv, to_select_json_string_compact, to_select_json_string_pretty, to_select_tsv,
    to_select_xml, SelectRowWriter, SelectTextFormat,
};
use rena_sparql::results_bin::{encode_select_bin, SelectBinStreamEncoder};
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, WriteTx};
use std::collections::{BTreeMap, HashMap};

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn plain(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn lit_int(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(nn(XSD_INT)),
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

fn open_test_ds(dir: &std::path::Path, tenant: u32, rows: usize) -> DiskDataset {
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    {
        let ds = DiskDataset::open_with_options(dir, tenant, opts).unwrap();
        let mut tx = ds.begin_write().unwrap();
        let p_name = nn("http://q195.example.org/p/name");
        let p_idx = nn("http://q195.example.org/p/idx");
        let p_tag = nn("http://q195.example.org/p/tag");
        for i in 0..rows {
            let s = iri(&format!(
                "http://q195.example.org/entities/row_{i:05}_padding_for_cold_str"
            ));
            let name = plain(&format!("Item-{i:05}-{}", "payload".repeat(6)));
            let tag = if i % 2 == 0 {
                lit_lang("LabelMix", "en-US")
            } else {
                lit_lang("labelmix", "EN-us")
            };
            tx.insert(&Quad {
                g: None,
                s: s.clone(),
                p: p_name.clone(),
                o: name,
            })
            .unwrap();
            tx.insert(&Quad {
                g: None,
                s: s.clone(),
                p: p_idx.clone(),
                o: lit_int(i as i64),
            })
            .unwrap();
            tx.insert(&Quad {
                g: None,
                s,
                p: p_tag.clone(),
                o: tag,
            })
            .unwrap();
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }
    let reopen_opts = DiskOptions {
        dict_cache_max_bytes: 0,
        page_cache_max_bytes: 0,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        ..DiskOptions::default()
    };
    DiskDataset::open_with_options(dir, tenant, reopen_opts).unwrap()
}

fn canonical_rows(vars: &[String], rows: &[Bindings]) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<Vec<(String, String)>> = rows
        .iter()
        .map(|r| {
            let mut m = BTreeMap::new();
            for v in vars {
                if let Some(t) = r.get(v) {
                    m.insert(v.clone(), format!("{t:?}"));
                }
            }
            m.into_iter().collect()
        })
        .collect();
    out.sort();
    out
}

fn ordered_rows(vars: &[String], rows: &[Bindings]) -> Vec<Vec<(String, Option<Term>)>> {
    rows.iter()
        .map(|r| {
            vars.iter()
                .map(|v| (v.clone(), r.get(v).cloned()))
                .collect()
        })
        .collect()
}

fn collect_via_stream(
    ds: &DiskDataset,
    sparql: &str,
    cfg: &ExecConfig,
) -> (Vec<String>, Vec<Vec<Option<Term>>>, u64) {
    let q = parse_query(sparql).unwrap();
    let plan = compile_select_ask_plan(&q, cfg).unwrap().unwrap();
    let mut stream = open_compiled_select_stream(ds.default_graph().unwrap(), &plan, cfg).unwrap();
    let mut row_buf = Vec::new();
    let mut rows = Vec::new();
    while stream.next_decoded_row(&mut row_buf).unwrap() {
        rows.push(row_buf.clone());
    }
    (plan.vars.clone(), rows, stream.rows_seen())
}

fn slice_to_bindings(vars: &[String], rows: &[Vec<Option<Term>>]) -> Vec<Bindings> {
    rows.iter()
        .map(|r| {
            let mut m = HashMap::new();
            for (i, v) in vars.iter().enumerate() {
                if let Some(t) = r.get(i).and_then(Option::as_ref) {
                    m.insert(v.clone(), t.clone());
                }
            }
            m
        })
        .collect()
}

#[test]
fn adaptive_select_batch_ttfb_pending_err_and_max_records_clamp() {
    let dir = tempfile::tempdir().unwrap();
    let ds = open_test_ds(dir.path(), 1955, 80);
    let cfg = ExecConfig::default();

    // 1. 不支持原生预解码的算子（如 UNION 分支）走 AdaptiveSelectBatch，仅需 <= 32 行即可首行返回
    let sparql = "SELECT ?s ?name WHERE { \
        { ?s <http://q195.example.org/p/name> ?name } \
        UNION \
        { ?s <http://q195.example.org/p/tag> ?name } \
    }";
    let q = parse_query(sparql).unwrap();
    let plan = compile_select_ask_plan(&q, &cfg).unwrap().unwrap();

    // max_records=10 时拉取前 10 行绝不能因批预拉 32 行误触发 ResourceLimit！
    {
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + std::time::Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 10,
            memory_lease: None,
        });
        let mut stream =
            open_compiled_select_stream(ds.default_graph().unwrap(), &plan, &cfg).unwrap();
        let mut row_buf = Vec::new();
        for i in 0..10 {
            assert!(
                stream.next_decoded_row(&mut row_buf).unwrap(),
                "row {i} under max_records=10 must succeed without wave over-pull"
            );
        }
        assert_eq!(stream.rows_seen(), 10);
        let err = stream.next_decoded_row(&mut row_buf).unwrap_err();
        assert!(matches!(err, QueryError::ResourceLimit(_)), "got {err:?}");
    }

    // 2. pending_err：带 FILTER 的流在波内触发 ResourceLimit 时，必须先交付全部前缀有效行再返回 Err
    let filtered_sparql = "SELECT ?s ?idx WHERE { \
        ?s <http://q195.example.org/p/idx> ?idx . \
        FILTER (?idx >= 0) \
    }";
    let fq = parse_query(filtered_sparql).unwrap();
    let fplan = compile_select_ask_plan(&fq, &cfg).unwrap().unwrap();
    {
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + std::time::Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 5,
            memory_lease: None,
        });
        let mut stream =
            open_compiled_select_stream(ds.default_graph().unwrap(), &fplan, &cfg).unwrap();
        let mut row_buf = Vec::new();
        let mut delivered = 0usize;
        let mut got_err = None;
        loop {
            match stream.next_decoded_row(&mut row_buf) {
                Ok(true) => delivered += 1,
                Ok(false) => break,
                Err(e) => {
                    got_err = Some(e);
                    break;
                }
            }
        }
        assert_eq!(delivered, 5);
        assert!(matches!(got_err, Some(QueryError::ResourceLimit(_))));
    }
}

#[test]
fn predecode_through_slice_project_orderby_topk_ephemeral_and_lang_case() {
    let dir = tempfile::tempdir().unwrap();
    let ds = open_test_ds(dir.path(), 1956, 90);
    let cfg = ExecConfig::default();

    // 1. Slice(OFFSET + LIMIT) -> Project -> OrderBy（逆序 pop、0xF 动态表达式、@lang 原样保留）
    let sparql_ob = "SELECT ?idx ?tag (CONCAT(STR(?idx), \"-dyn\") AS ?dyn) WHERE { \
        ?s <http://q195.example.org/p/idx> ?idx ; \
           <http://q195.example.org/p/tag> ?tag . \
    } ORDER BY DESC(?idx) ?s OFFSET 15 LIMIT 18";
    let q_ob = parse_query(sparql_ob).unwrap();
    let plan_ob = compile_select_ask_plan(&q_ob, &cfg).unwrap().unwrap();
    let QueryResult::Select(expected_ob) =
        execute_compiled_select_ask(&ds, &plan_ob, &cfg).unwrap()
    else {
        panic!("expected Select");
    };
    let (_, _, seen_ob_full) = collect_via_stream(
        &ds,
        "SELECT ?idx ?tag (CONCAT(STR(?idx), \"-dyn\") AS ?dyn) WHERE { \
            ?s <http://q195.example.org/p/idx> ?idx ; \
               <http://q195.example.org/p/tag> ?tag . \
        } ORDER BY DESC(?idx) ?s",
        &cfg,
    );
    let (vars_ob, slices_ob, seen_ob) = collect_via_stream(&ds, sparql_ob, &cfg);
    assert_eq!(slices_ob.len(), 18);
    // rows_seen 不得因 OrderBy 预解码按批次输出不同行数而变化
    assert_eq!(
        seen_ob, seen_ob_full,
        "OrderBy predecode must not double-count rows_seen"
    );
    let got_ob = slice_to_bindings(&vars_ob, &slices_ob);
    assert_eq!(
        ordered_rows(&vars_ob, &got_ob),
        ordered_rows(&vars_ob, &expected_ob)
    );
    // 90 行 DESC(?idx) OFFSET 15 -> 首行 idx = 74（偶数 -> en-US），次行 idx = 73（奇数 -> EN-us）
    assert_eq!(slices_ob[0][1], Some(lit_lang("LabelMix", "en-US")));
    assert_eq!(slices_ob[1][1], Some(lit_lang("labelmix", "EN-us")));

    // 2. TopK（正序 self.results，同样绝不重复计 rows_seen）
    let sparql_topk = "SELECT ?idx ?name WHERE { \
        ?s <http://q195.example.org/p/idx> ?idx ; \
           <http://q195.example.org/p/name> ?name . \
    } ORDER BY ?idx OFFSET 4 LIMIT 9";
    let q_tk = parse_query(sparql_topk).unwrap();
    let plan_tk = compile_select_ask_plan(&q_tk, &cfg).unwrap().unwrap();
    let QueryResult::Select(expected_tk) =
        execute_compiled_select_ask(&ds, &plan_tk, &cfg).unwrap()
    else {
        panic!("expected Select");
    };
    let (_, _, seen_tk_full) = collect_via_stream(
        &ds,
        "SELECT ?idx ?name WHERE { \
            ?s <http://q195.example.org/p/idx> ?idx ; \
               <http://q195.example.org/p/name> ?name . \
        } ORDER BY ?idx LIMIT 90",
        &cfg,
    );
    let (vars_tk, slices_tk, seen_tk) = collect_via_stream(&ds, sparql_topk, &cfg);
    assert_eq!(slices_tk.len(), 9);
    assert_eq!(
        seen_tk, seen_tk_full,
        "TopK predecode must not double-count rows_seen"
    );
    let got_tk = slice_to_bindings(&vars_tk, &slices_tk);
    assert_eq!(
        ordered_rows(&vars_tk, &got_tk),
        ordered_rows(&vars_tk, &expected_tk)
    );
}

#[test]
fn vec_sort_vec_inl_and_seven_format_plus_rsrb_byte_parity() {
    let dir = tempfile::tempdir().unwrap();
    // 1100 行触发并行 VecSort（>= PARALLEL_SORT_THRESHOLD）与 VecInl 融合列块批解码
    let ds = open_test_ds(dir.path(), 1957, 1100);
    let cfg = ExecConfig::default();

    let sparql_sort = "SELECT ?s ?name ?tag WHERE { \
        ?s <http://q195.example.org/p/name> ?name ; \
           <http://q195.example.org/p/tag> ?tag . \
    } ORDER BY ?name ?s";
    let q_sort = parse_query(sparql_sort).unwrap();
    let plan_sort = compile_select_ask_plan(&q_sort, &cfg).unwrap().unwrap();
    let QueryResult::Select(ref_rows) = execute_compiled_select_ask(&ds, &plan_sort, &cfg).unwrap()
    else {
        panic!("expected Select");
    };
    let (_, _, seen_limit1) = collect_via_stream(&ds, &format!("{sparql_sort} LIMIT 1"), &cfg);
    let (vars, slices, seen) = collect_via_stream(&ds, sparql_sort, &cfg);
    assert_eq!(slices.len(), 1100);
    assert!(seen >= 1100);
    assert_eq!(
        seen, seen_limit1,
        "OrderBy VecSort emission must not alter rows_seen"
    );
    let got_rows = slice_to_bindings(&vars, &slices);
    assert_eq!(
        ordered_rows(&vars, &got_rows),
        ordered_rows(&vars, &ref_rows)
    );

    // 7 序列化格式（5 文本流式格式 + RSRB 列式二进制）逐字节对拍
    let sparql_sub = "SELECT ?s ?name ?tag WHERE { \
        ?s <http://q195.example.org/p/idx> ?idx ; \
           <http://q195.example.org/p/name> ?name ; \
           <http://q195.example.org/p/tag> ?tag . \
        FILTER (?idx < 120) \
    }";
    let q_sub = parse_query(sparql_sub).unwrap();
    let plan_sub = compile_select_ask_plan(&q_sub, &cfg).unwrap().unwrap();
    let QueryResult::Select(expected) = execute_compiled_select_ask(&ds, &plan_sub, &cfg).unwrap()
    else {
        panic!("expected Select");
    };
    let (sub_vars, sub_slices, _) = collect_via_stream(&ds, sparql_sub, &cfg);
    assert_eq!(sub_slices.len(), 120);
    let stream_bindings = slice_to_bindings(&sub_vars, &sub_slices);
    assert_eq!(
        canonical_rows(&sub_vars, &stream_bindings),
        canonical_rows(&sub_vars, &expected)
    );

    for fmt in [
        SelectTextFormat::JsonPretty,
        SelectTextFormat::JsonCompact,
        SelectTextFormat::Xml,
        SelectTextFormat::Csv,
        SelectTextFormat::Tsv,
    ] {
        let mut buf = Vec::new();
        let mut w = SelectRowWriter::new(fmt, sub_vars.clone());
        w.write_header(&mut buf).unwrap();
        for row in &sub_slices {
            w.write_row_slice(&mut buf, row).unwrap();
        }
        w.write_footer(&mut buf).unwrap();
        let actual = String::from_utf8(buf).unwrap();
        let ref_str = match fmt {
            SelectTextFormat::JsonPretty => {
                to_select_json_string_pretty(&sub_vars, &stream_bindings)
            }
            SelectTextFormat::JsonCompact => {
                to_select_json_string_compact(&sub_vars, &stream_bindings)
            }
            SelectTextFormat::Xml => to_select_xml(&sub_vars, &stream_bindings),
            SelectTextFormat::Csv => to_select_csv(&sub_vars, &stream_bindings),
            SelectTextFormat::Tsv => to_select_tsv(&sub_vars, &stream_bindings),
        };
        assert_eq!(actual, ref_str, "text format parity failed for {fmt:?}");
    }

    let mut slice_bin = Vec::new();
    let mut enc =
        SelectBinStreamEncoder::new(&sub_vars, rena_sparql::results_bin::DEFAULT_ROW_GROUP_SIZE);
    enc.write_header(&mut slice_bin).unwrap();
    for row in &sub_slices {
        enc.push_row_slice(&mut slice_bin, row).unwrap();
    }
    enc.finish(&mut slice_bin).unwrap();
    assert_eq!(slice_bin, encode_select_bin(&sub_vars, &stream_bindings));
}
