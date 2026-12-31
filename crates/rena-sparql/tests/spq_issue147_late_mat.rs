//! Issue `#147` + `#20` (`Debt #5`) 全链路整数 `SlotVal` / Pull 式流执行 / 切片序列化 TDD 回归测试（`T-01..T-11`）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use rena_sparql::algebra;
use rena_sparql::error::QueryError;
use rena_sparql::exec::guard::{set_query_guard, GlobalQueryMemoryPool, QueryGuard};
use rena_sparql::exec::join::JoinAlgorithm;
use rena_sparql::exec::physical::{PhysicalOp, WallInstant};
use rena_sparql::exec::slot::{CanonLangKey, SlotRow, SlotVal, VarLayout, SLOT_UNBOUND};
use rena_sparql::exec::{
    compile_select_ask_plan, execute_compiled_select_ask, execute_query_with_config,
    open_algebra_select_stream, open_compiled_select_stream, open_select_stream, plan_needs_hnsw,
    Bindings, ExecConfig, QueryResult, SelectRowStream,
};
use rena_sparql::parser::{parse_query, parse_update};
use rena_sparql::results::{
    to_select_csv, to_select_json_string_compact, to_select_json_string_pretty, to_select_tsv,
    to_select_xml, SelectRowWriter, SelectTextFormat,
};
use rena_sparql::results_bin::{encode_select_bin, SelectBinStreamEncoder};
use rena_sparql::update::execute_update_with_hook;
use rena_sparql::update_atomic::{execute_update_atomic, AtomicUpdateLimits, OverlayGraph};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, StorageError, WriteTx};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DBL: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_BOOL: &str = "http://www.w3.org/2001/XMLSchema#boolean";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn iri(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn lit(lex: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: Some(nn(dt)),
        lang: None,
        dir: None,
    })
}

fn plain(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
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

fn assert_send<T: Send>() {}

fn collect_stream_bindings<G: Graph>(
    graph: G,
    sparql: &str,
    cfg: &ExecConfig,
) -> Result<(Vec<String>, Vec<Bindings>, u64), QueryError> {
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
    let seen = stream.rows_seen();
    Ok((vars, out, seen))
}

fn run_disk_materialized(ds: &DiskDataset, sparql: &str, cfg: &ExecConfig) -> Vec<Bindings> {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query_with_config(ds, &alg, cfg).unwrap() {
        QueryResult::Select(rows) => rows,
        other => panic!("expected Select, got {other:?}"),
    }
}

fn canonical_sorted_rows(vars: &[String], rows: Vec<Bindings>) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<Vec<(String, String)>> = rows
        .into_iter()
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

#[test]
fn t01_deep_var_layout_slot_row_and_cross_commit_plan_freshness() {
    // 强类型隔离：CanonLangKey 与 SlotVal 类型完全独立且 SelectRowStream<DiskGraph>: Send
    assert_send::<SelectRowStream<rena_storage::disk::DiskGraph>>();
    let _: CanonLangKey;
    assert!(SLOT_UNBOUND.is_unbound());

    // 2000 层左深 Join 链：VarLayout::from_plan 必须迭代遍历不栈溢出
    let mut op = PhysicalOp::Empty;
    for i in 0..2000usize {
        op = PhysicalOp::Join {
            left: Box::new(op),
            right: Box::new(PhysicalOp::Values {
                vars: vec![algebra::Variable(format!("v_{i}"))],
                rows: vec![],
            }),
            algorithm: JoinAlgorithm::IndexNestedLoop { keys: vec![] },
        };
    }
    let proj = vec!["v_1999".to_string(), "v_0".to_string()];
    let layout = VarLayout::from_plan(&op, &proj);
    assert_eq!(layout.proj_len(), 2);
    assert_eq!(layout.slot_of("v_1999"), Some(0));
    assert_eq!(layout.slot_of("v_0"), Some(1));
    assert_eq!(layout.total_len(), 2000);

    // <=8 内联 vs >8 堆分配 SlotRow
    let mut small = SlotRow::new(8);
    assert!(small.is_inline());
    small.set(7, SlotVal(42));
    assert_eq!(small.get(7), SlotVal(42));
    let mut large = SlotRow::new(9);
    assert!(!large.is_inline());
    large.set(8, SlotVal(99));
    assert_eq!(large.get(8), SlotVal(99));

    // CompiledSelectAskPlan 跨提交更新无陈旧谓词/图 ID
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1471).unwrap();
    let q =
        parse_query("SELECT ?s ?o WHERE { GRAPH <urn:g_late> { ?s <urn:p_late> ?o } }").unwrap();
    let cfg = ExecConfig::default();
    let plan = compile_select_ask_plan(&q, &cfg).unwrap().unwrap();
    assert!(!plan.needs_hnsw);
    assert!(!plan_needs_hnsw(&plan.physical));

    // 第 1 次执行：谓词和图尚未入典，必返回 0 行
    match execute_compiled_select_ask(&ds, &plan, &cfg).unwrap() {
        QueryResult::Select(rows) => assert!(rows.is_empty()),
        _ => panic!("expected Select"),
    }

    // 提交新增该命名图和谓词
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(nn("urn:g_late")),
            s: iri("urn:s1"),
            p: nn("urn:p_late"),
            o: plain("hello"),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    // 复用同一 CompiledSelectAskPlan，必须看到新提交结果
    let (_, streamed, _) = collect_stream_bindings(
        ds.default_graph().unwrap(),
        "SELECT ?s ?o WHERE { GRAPH <urn:g_late> { ?s <urn:p_late> ?o } }",
        &cfg,
    )
    .unwrap();
    assert_eq!(streamed.len(), 1);
    assert_eq!(streamed[0].get("o"), Some(&plain("hello")));
    match execute_compiled_select_ask(&ds, &plan, &cfg).unwrap() {
        QueryResult::Select(rows) => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get("o"), Some(&plain("hello")));
        }
        _ => panic!("expected Select"),
    }
}

#[test]
fn t02_t03_union_empty_default_overlay_memory_and_occ_phantom() {
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 1472).unwrap();
    let mem = MemoryDataset::new(1472);
    let seed = vec![
        Quad::triple(iri("urn:s0"), nn("urn:p"), plain("def_val")),
        Quad {
            g: Some(nn("urn:g1")),
            s: iri("urn:s1"),
            p: nn("urn:p"),
            o: plain("shared"),
        },
        Quad {
            g: Some(nn("urn:g2")),
            s: iri("urn:s1"),
            p: nn("urn:p"),
            o: plain("shared"),
        },
        Quad {
            g: Some(nn("urn:g2")),
            s: iri("urn:s2"),
            p: nn("urn:p"),
            o: plain("g2_only"),
        },
    ];
    {
        let mut tx = disk.begin_write().unwrap();
        for q in &seed {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }
    {
        let mut tx = mem.begin_write().unwrap();
        for q in &seed {
            tx.insert(q).unwrap();
        }
        tx.commit().unwrap();
    }

    // 多 FROM 去重、仅 FROM NAMED 空默认图、union_default
    let queries = [
        (
            "SELECT ?s ?o FROM <urn:g1> FROM <urn:g2> WHERE { ?s <urn:p> ?o }",
            false,
        ),
        (
            "SELECT ?s ?o FROM NAMED <urn:g1> WHERE { ?s <urn:p> ?o }",
            false,
        ),
        (
            "SELECT ?s ?o FROM NAMED <urn:g1> WHERE { ?s <urn:p> ?o }",
            true,
        ),
        ("SELECT ?s ?o WHERE { ?s <urn:p> ?o }", true),
        ("SELECT ?s ?o FROM <urn:g1> WHERE { ?s <urn:p> ?o }", true),
    ];
    for (sparql, union_default) in queries {
        let cfg = ExecConfig {
            union_default,
            ..Default::default()
        };
        let (vars, disk_rows, _) =
            collect_stream_bindings(disk.default_graph().unwrap(), sparql, &cfg).unwrap();
        let (_, mem_rows, _) =
            collect_stream_bindings(mem.default_graph().unwrap(), sparql, &cfg).unwrap();
        let expected = run_disk_materialized(&disk, sparql, &cfg);
        assert_eq!(
            canonical_sorted_rows(&vars, disk_rows.clone()),
            canonical_sorted_rows(&vars, expected.clone()),
            "Disk stream parity failed for {sparql} (union={union_default})"
        );
        assert_eq!(
            canonical_sorted_rows(&vars, mem_rows),
            canonical_sorted_rows(&vars, expected),
            "Memory fallback parity failed for {sparql} (union={union_default})"
        );
    }

    // OverlayGraph 回退一致性（via execute_update_atomic pre-commit OverlayGraph 视图）
    struct BorrowedGraph<'a, G: Graph>(&'a G);
    impl<G: Graph> Graph for BorrowedGraph<'_, G> {
        fn quads(
            &self,
            s: Option<&Term>,
            p: Option<&NamedNode>,
            o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.0.quads(s, p, o)
        }
        fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
            self.0.named_graphs()
        }
        fn len(&self) -> usize {
            self.0.len()
        }
        fn quads_in_graph(
            &self,
            g: &NamedNode,
            s: Option<&Term>,
            p: Option<&NamedNode>,
            o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.0.quads_in_graph(g, s, p, o)
        }
        fn has_named_graph_registry(&self) -> bool {
            self.0.has_named_graph_registry()
        }
        fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
            self.0.named_graph_exists(graph)
        }
    }
    let ov_upd = parse_update(
        "DELETE { <urn:s0> <urn:p> \"def_val\" } INSERT { <urn:s_ov> <urn:p> \"ov_val\" } WHERE {}",
    )
    .unwrap();
    let mut pre_commit =
        |overlay: &OverlayGraph<'_, rena_storage::disk::DiskGraph>| -> Result<(), String> {
            let (ov_vars, ov_rows, _) = collect_stream_bindings(
                BorrowedGraph(overlay),
                "SELECT ?s ?o WHERE { ?s <urn:p> ?o }",
                &ExecConfig::default(),
            )
            .unwrap();
            let ov_sorted = canonical_sorted_rows(&ov_vars, ov_rows);
            assert!(ov_sorted
                .iter()
                .any(|r| format!("{r:?}").contains("ov_val")));
            assert!(!ov_sorted
                .iter()
                .any(|r| format!("{r:?}").contains("def_val")));
            Ok(())
        };
    execute_update_atomic::<_, _, String>(
        &disk,
        &ov_upd,
        None,
        AtomicUpdateLimits::default(),
        Some(&mut pre_commit),
        &mut |_, _, _| Ok(()),
    )
    .unwrap();

    // OCC Phantom 防漏检：0xF 未入典常量与空 CREATE GRAPH 并发均必须触发重评
    struct StaleFirstDisk {
        disk: DiskDataset,
        stale: RefCell<Option<rena_storage::disk::DiskGraph>>,
    }
    impl Dataset for StaleFirstDisk {
        type G = rena_storage::disk::DiskGraph;
        type Tx = rena_storage::disk::DiskTx;
        fn tenant(&self) -> rena_storage::TenantId {
            self.disk.tenant()
        }
        fn default_graph(&self) -> Result<Self::G, StorageError> {
            if let Some(g) = self.stale.borrow_mut().take() {
                return Ok(g);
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
    }

    let occ_dir = tempfile::tempdir().unwrap();
    let occ_disk = DiskDataset::open(occ_dir.path(), 1473).unwrap();
    {
        let mut tx = occ_disk.begin_write().unwrap();
        tx.insert(&Quad::triple(iri("urn:seed"), nn("urn:p"), plain("1")))
            .unwrap();
        tx.commit().unwrap();
    }
    let old_snap = occ_disk.default_graph().unwrap();
    // 并发提交创建空具名图 <urn:empty_new>（quads=[], touched_graph_directory=true）及未入典对象 "fresh_0xf"
    {
        let mut tx = occ_disk.begin_write().unwrap();
        tx.create_graph(&nn("urn:empty_new")).unwrap();
        tx.insert(&Quad::triple(
            iri("urn:late_s"),
            nn("urn:p"),
            plain("fresh_0xf"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let wrapper = StaleFirstDisk {
        disk: occ_disk,
        stale: RefCell::new(Some(old_snap)),
    };
    let upd = parse_update(
        "INSERT { ?seed <urn:touched> \"yes\" . <urn:res> <urn:saw_eph> ?ls . <urn:res> <urn:saw_graph> ?g } \
         WHERE { ?seed <urn:p> \"1\" . OPTIONAL { ?ls <urn:p> \"fresh_0xf\" } . OPTIONAL { GRAPH <urn:empty_new> { } BIND(<urn:empty_new> AS ?g) } }",
    )
    .unwrap();
    execute_update_with_hook(&wrapper, &upd, &mut |_, _, _| Ok(())).unwrap();
    let check_rows = run_disk_materialized(
        &wrapper.disk,
        "SELECT ?s ?g WHERE { <urn:res> <urn:saw_eph> ?s . <urn:res> <urn:saw_graph> ?g }",
        &ExecConfig::default(),
    );
    assert_eq!(check_rows.len(), 1, "0xF 与空图目录 Phantom 必须重评成功");
    assert_eq!(check_rows[0].get("s"), Some(&iri("urn:late_s")));
    assert_eq!(check_rows[0].get("g"), Some(&iri("urn:empty_new")));

    // 开放谓词 (?ls ?vp "fresh_open_0xf") 经 resolve_term_id NotFound 短路也必须触发重评
    let old_snap2 = wrapper.disk.default_graph().unwrap();
    {
        let mut tx = wrapper.disk.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("urn:open_s"),
            nn("urn:open_p"),
            plain("fresh_open_0xf"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let wrapper2 = StaleFirstDisk {
        disk: wrapper.disk,
        stale: RefCell::new(Some(old_snap2)),
    };
    let upd2 = parse_update(
        "INSERT { ?seed <urn:touched2> \"yes\" . <urn:res2> <urn:saw_open> ?ls } \
         WHERE { ?seed <urn:p> \"1\" . OPTIONAL { ?ls ?vp \"fresh_open_0xf\" } }",
    )
    .unwrap();
    execute_update_with_hook(&wrapper2, &upd2, &mut |_, _, _| Ok(())).unwrap();
    let check_rows2 = run_disk_materialized(
        &wrapper2.disk,
        "SELECT ?s WHERE { <urn:res2> <urn:saw_open> ?s }",
        &ExecConfig::default(),
    );
    assert_eq!(check_rows2.len(), 1, "开放谓词 0xF Phantom 必须重评成功");
    assert_eq!(check_rows2[0].get("s"), Some(&iri("urn:open_s")));
}

#[test]
fn t04_lang_tag_case_insensitivity_and_original_case_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1474).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("urn:a1"),
            nn("urn:lbl"),
            lang_lit("hello", "en"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:a2"),
            nn("urn:lbl"),
            lang_lit("hello", "EN"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:b1"),
            nn("urn:tag"),
            lang_lit("hello", "En"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(iri("urn:r1"), nn("urn:rel"), iri("urn:r2")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:r2"), nn("urn:rel"), iri("urn:r3")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:r3"), nn("urn:rel"), iri("urn:r1")))
            .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:r1"),
            nn("urn:txt"),
            lang_lit("ring", "en"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:r2"),
            nn("urn:txt"),
            lang_lit("ring", "EN"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:r3"),
            nn("urn:txt"),
            lang_lit("ring", "eN"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let queries = [
        // INL 连接 + sameTerm
        "SELECT ?a ?b ?l1 ?l2 WHERE { ?a <urn:lbl> ?l1 . ?b <urn:tag> ?l2 . FILTER(sameTerm(?l1, ?l2)) }",
        // HashJoin 连接（强制多值同标签）
        "SELECT ?a ?l WHERE { { ?a <urn:lbl> ?l } . { ?b <urn:tag> ?l } }",
        // Distinct 折叠 @lang 并保留首次原大小写
        "SELECT DISTINCT ?l WHERE { ?a <urn:lbl> ?l }",
        // Minus 按 @lang 大小写无关减法
        "SELECT ?a ?l WHERE { ?a <urn:lbl> ?l MINUS { ?b <urn:tag> ?l } }",
        // GroupBy 分组键折叠 @lang
        "SELECT ?l (COUNT(?a) AS ?c) WHERE { ?a <urn:lbl> ?l } GROUP BY ?l",
        // WCOJ 3-环含 @lang 公共文本变量
        "SELECT ?x ?y ?z ?t WHERE { ?x <urn:rel> ?y . ?y <urn:rel> ?z . ?z <urn:rel> ?x . ?x <urn:txt> ?t . ?y <urn:txt> ?t . ?z <urn:txt> ?t }",
    ];
    for sparql in queries {
        let cfg = ExecConfig::default();
        let (vars, got, _) =
            collect_stream_bindings(ds.default_graph().unwrap(), sparql, &cfg).unwrap();
        let expected = run_disk_materialized(&ds, sparql, &cfg);
        assert_eq!(
            canonical_sorted_rows(&vars, got),
            canonical_sorted_rows(&vars, expected),
            "@lang parity failed on: {sparql}"
        );
    }
}

#[test]
fn t05_in_not_in_vs_eq_ne_dual_track_and_special_literals() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1475).unwrap();
    let tt_nan = Term::Triple(Arc::new(TripleTerm::new(
        iri("urn:s"),
        nn("urn:p"),
        lit("NaN", XSD_DBL),
    )));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s_int"),
            nn("urn:v"),
            lit("01", XSD_INT),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s_bool1"),
            nn("urn:v"),
            lit("1", XSD_BOOL),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s_nan"),
            nn("urn:v"),
            lit("NaN", XSD_DBL),
        ))
        .unwrap();
        tx.insert(&Quad::triple(iri("urn:s_tt"), nn("urn:v"), tt_nan))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:s_f1"), nn("urn:v"), plain("alpha")))
            .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s_unbound"),
            nn("urn:other"),
            plain("keep"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let queries = [
        // 1. "01"^^xsd:integer = 1 (true) & 1 = 1.0 (true)
        "SELECT ?s WHERE { ?s <urn:v> ?v . FILTER(?v = 1 && ?v = 1.0) }",
        // 2. "1"^^xsd:boolean = true -> false in physical.rs term_value_eq
        "SELECT ?s WHERE { ?s <urn:v> ?v . FILTER(?v = true) }",
        // 3. TripleTerm(NaN) = TripleTerm(NaN) -> false while sameTerm(NaN, NaN) -> true
        "SELECT ?s WHERE { ?s <urn:v> ?v . FILTER(?v = ?v) }",
        "SELECT ?s WHERE { ?s <urn:v> ?v . FILTER(sameTerm(?v, \"NaN\"^^<http://www.w3.org/2001/XMLSchema#double>)) }",
        // 4. IN / NOT IN skipping RHS non-static Eval error, plus !(UNDEF IN (1)) -> false
        "SELECT ?s WHERE { ?s ?p ?o . OPTIONAL { ?s <urn:v> ?u } . FILTER(?o IN (?u, \"alpha\", 1)) }",
        "SELECT ?s WHERE { ?s ?p ?o . OPTIONAL { ?s <urn:v> ?u } . FILTER(!(?u IN (1, 2))) }",
        // 5. F1 12-item plain literal IN fast path + @lang IN uses term_same_term
        "SELECT ?s WHERE { ?s <urn:v> ?v . FILTER(?v IN (\"k1\",\"k2\",\"k3\",\"k4\",\"k5\",\"k6\",\"k7\",\"k8\",\"k9\",\"k10\",\"k11\",\"alpha\")) }",
        // 6. no-TZ dateTime matches UTC instant in =
        "SELECT ?s WHERE { VALUES ?d { \"2026-01-01T00:00:00\"^^<http://www.w3.org/2001/XMLSchema#dateTime> } FILTER(?d = \"2026-01-01T00:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime>) BIND(\"ok\" AS ?s) }",
    ];
    for sparql in queries {
        let cfg = ExecConfig::default();
        let (vars, got, _) =
            collect_stream_bindings(ds.default_graph().unwrap(), sparql, &cfg).unwrap();
        let expected = run_disk_materialized(&ds, sparql, &cfg);
        assert_eq!(
            canonical_sorted_rows(&vars, got),
            canonical_sorted_rows(&vars, expected),
            "expr dual-track parity failed on: {sparql}"
        );
    }
}

#[test]
fn t06_t07_inl_dynamic_unbound_graph_empty_and_wcoj_self_join() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1476).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.create_graph(&nn("urn:g_empty")).unwrap();
        tx.insert(&Quad {
            g: Some(nn("urn:g_nonempty")),
            s: iri("urn:n1"),
            p: nn("urn:gp"),
            o: plain("v1"),
        })
        .unwrap();
        tx.insert(&Quad::triple(iri("urn:a"), nn("urn:id"), plain("1")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:b"), nn("urn:id"), plain("2")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:a"), nn("urn:ext"), iri("urn:x1")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:x1"), nn("urn:leaf"), plain("L1")))
            .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:b"),
            nn("urn:link"),
            plain("L_via_b"),
        ))
        .unwrap();
        // WCOJ 3-cycle + self-loop (?x :loop ?x)
        for u in ["urn:c1", "urn:c2", "urn:c3"] {
            tx.insert(&Quad::triple(iri(u), nn("urn:loop"), iri(u)))
                .unwrap();
        }
        tx.insert(&Quad::triple(iri("urn:c1"), nn("urn:e"), iri("urn:c2")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:c2"), nn("urn:e"), iri("urn:c3")))
            .unwrap();
        tx.insert(&Quad::triple(iri("urn:c3"), nn("urn:e"), iri("urn:c1")))
            .unwrap();
        tx.commit().unwrap();
    }

    let queries = [
        // InlChain 承接 OPTIONAL 动态 UNBOUND 掩码回溯（?x 时而绑定、时而 UNBOUND）
        "SELECT ?s ?x ?l WHERE { ?s <urn:id> ?i . OPTIONAL { ?s <urn:ext> ?x } . OPTIONAL { ?x <urn:leaf> ?l } }",
        // VALUES 含 UNDEF 经后续 INL 探测
        "SELECT ?s ?l WHERE { VALUES (?s ?x) { (<urn:a> UNDEF) (<urn:a> <urn:x1>) (<urn:b> <urn:b>) } ?x <urn:leaf> ?l }",
        // GRAPH ?g 包含空具名图语义
        "SELECT ?g WHERE { GRAPH ?g { } }",
        "SELECT ?g ?s WHERE { GRAPH ?g { OPTIONAL { ?s <urn:gp> ?o } } }",
        // PhysicalOp::Leapfrog 自连接 ?x <urn:loop> ?x + 环
        "SELECT ?x ?y ?z WHERE { ?x <urn:e> ?y . ?y <urn:e> ?z . ?z <urn:e> ?x . ?x <urn:loop> ?x }",
    ];
    for sparql in queries {
        let cfg = ExecConfig::default();
        let cfg_no_wcoj = ExecConfig {
            disable_wcoj: true,
            ..Default::default()
        };
        let (vars, got, _) =
            collect_stream_bindings(ds.default_graph().unwrap(), sparql, &cfg).unwrap();
        let expected = run_disk_materialized(&ds, sparql, &cfg_no_wcoj);
        assert_eq!(
            canonical_sorted_rows(&vars, got),
            canonical_sorted_rows(&vars, expected),
            "INL / GRAPH / WCOJ parity failed on: {sparql}"
        );
    }
}

#[test]
fn t08_t10_slice_early_stop_group_poison_and_topk_distinct_fence() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1478).unwrap();
    let tt = Term::Triple(Arc::new(TripleTerm::new(
        iri("urn:ts"),
        nn("urn:tp"),
        plain("to"),
    )));
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..40i64 {
            tx.insert(&Quad::triple(
                iri(&format!("urn:r{i:02}")),
                nn("urn:seq"),
                lit(&i.to_string(), XSD_INT),
            ))
            .unwrap();
        }
        // GroupSum / Avg poisoned vs skipped Err(Value)
        tx.insert(&Quad::triple(
            iri("urn:g_bad"),
            nn("urn:val"),
            lit("10", XSD_INT),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:g_bad"),
            nn("urn:val"),
            plain("oops"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(iri("urn:g_tt"), nn("urn:tt"), tt))
            .unwrap();
        // OrderBy + Distinct vs Reduced 测试数据
        for (i, k) in [(0, "A"), (1, "A"), (2, "B"), (3, "C")] {
            tx.insert(&Quad::triple(
                iri(&format!("urn:d{i}")),
                nn("urn:k"),
                plain(k),
            ))
            .unwrap();
            tx.insert(&Quad::triple(
                iri(&format!("urn:d{i}")),
                nn("urn:score"),
                lit(&i.to_string(), XSD_INT),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. Slice(LIMIT 2) 早停：max_records=5 小于 40 条总数据也必须成功返回 2 行
    {
        let _qh = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 5,
            memory_lease: None,
        });
        let (vars, rows, seen) = collect_stream_bindings(
            ds.default_graph().unwrap(),
            "SELECT ?s WHERE { ?s <urn:seq> ?v } LIMIT 2",
            &ExecConfig::default(),
        )
        .unwrap();
        assert_eq!(vars, vec!["s".to_string()]);
        assert_eq!(rows.len(), 2);
        assert!(
            seen <= 5,
            "Slice(LIMIT 2) must early-stop within guard limit, seen={seen}"
        );
    }

    // 2. GroupStream 空输入无 GROUP BY (Count=0, Sum=0, GroupConcat="", Avg/Min/Max/Sample=UNDEF)
    // + poisoned Sum/Avg + GroupConcat(Triple => "")
    // + Top-K Slice -> [Reduced] -> Project -> OrderBy vs Slice -> Distinct -> Project -> OrderBy
    let group_and_topk_queries = [
        "SELECT (COUNT(*) AS ?c) (COUNT(?x) AS ?cx) (SUM(?x) AS ?sum) (AVG(?x) AS ?avg) (MIN(?x) AS ?min) (MAX(?x) AS ?max) (SAMPLE(?x) AS ?samp) (GROUP_CONCAT(?x; separator=\",\") AS ?gc) WHERE { ?s <urn:nonexistent> ?x }",
        "SELECT (SUM(?v) AS ?sum) (AVG(?v) AS ?avg) WHERE { <urn:g_bad> <urn:val> ?v }",
        "SELECT (SUM(?u) AS ?sum) (AVG(?u) AS ?avg) WHERE { ?s <urn:seq> ?n . OPTIONAL { ?s <urn:nonexistent> ?u } }",
        "SELECT (GROUP_CONCAT(?t; separator=\",\") AS ?gc) WHERE { <urn:g_tt> <urn:tt> ?t }",
        "SELECT DISTINCT ?k WHERE { ?d <urn:k> ?k ; <urn:score> ?sc } ORDER BY ?sc LIMIT 2",
        "SELECT REDUCED ?k WHERE { ?d <urn:k> ?k ; <urn:score> ?sc } ORDER BY ?sc LIMIT 2",
        "SELECT ?s ?v WHERE { ?s <urn:seq> ?v } ORDER BY DESC(?v) OFFSET 3 LIMIT 4",
    ];
    for sparql in group_and_topk_queries {
        let cfg = ExecConfig::default();
        let (vars, got, _) =
            collect_stream_bindings(ds.default_graph().unwrap(), sparql, &cfg).unwrap();
        let expected = run_disk_materialized(&ds, sparql, &cfg);
        // 有 ORDER BY 校验严格顺序，其它对比多重集
        if sparql.contains("ORDER BY") {
            assert_eq!(
                got.len(),
                expected.len(),
                "ordered len mismatch on {sparql}"
            );
            for (g, e) in got.iter().zip(expected.iter()) {
                assert_eq!(g, e, "ordered row mismatch on {sparql}");
            }
        } else {
            assert_eq!(
                canonical_sorted_rows(&vars, got),
                canonical_sorted_rows(&vars, expected),
                "group parity failed on {sparql}"
            );
        }
    }

    // 3. GlobalQueryMemoryPool 极小上限触发 GlobalMemoryExhausted 且无泄漏归零
    let pool = Arc::new(GlobalQueryMemoryPool::new(4096));
    let lease = pool.try_acquire_lease().unwrap().unwrap();
    {
        let _qh = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 100_000,
            memory_lease: Some(Arc::clone(&lease)),
        });
        // 大量 Distinct 超出 64KB 本地暂存并冲破 4KB 全局内存池，必须传播 GlobalMemoryExhausted
        let mut big_values = String::from("SELECT DISTINCT ?x WHERE { VALUES ?x { ");
        for i in 0..1500usize {
            big_values.push_str(&format!("\"long_payload_value_for_oom_probe_{i:04}\" "));
        }
        big_values.push_str("} }");
        let res = collect_stream_bindings(
            ds.default_graph().unwrap(),
            &big_values,
            &ExecConfig::default(),
        );
        assert!(
            matches!(res, Err(QueryError::GlobalMemoryExhausted(_))),
            "expected GlobalMemoryExhausted, got {res:?}"
        );
    }
    drop(lease);
    assert_eq!(pool.used_bytes(), 0);
}

#[test]
fn t11_slice_writers_and_rsrb_encoder_seven_formats_byte_exact_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1479).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s1"),
            nn("urn:p"),
            lang_lit("hi", "EN"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s2"),
            nn("urn:p"),
            lit("42", XSD_INT),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s1"),
            nn("urn:opt"),
            plain("opt_val"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    let sparql =
        "SELECT ?z ?a ?opt WHERE { ?z <urn:p> ?a . OPTIONAL { ?z <urn:opt> ?opt } } ORDER BY ?z";
    let cfg = ExecConfig::default();
    let expected = run_disk_materialized(&ds, sparql, &cfg);
    let q = parse_query(sparql).unwrap();
    let plan = compile_select_ask_plan(&q, &cfg).unwrap().unwrap();

    // 通过 SelectRowStream 拉取 Option<Term> 切片并直写 5 文本格式 + RSRB（含 push_row/push_row_slice 混推）
    let mut slices: Vec<Vec<Option<Term>>> = Vec::new();
    let mut stream = open_select_stream(
        ds.default_graph().unwrap(),
        plan.from_default.clone(),
        plan.from_named.clone(),
        &plan.physical,
        plan.vars.clone(),
        Arc::clone(&plan.var_layout),
        plan.needs_named_graphs,
        plan.needs_now,
        &cfg,
    )
    .unwrap();
    let mut row_buf = Vec::new();
    while stream.next_decoded_row(&mut row_buf).unwrap() {
        slices.push(row_buf.clone());
    }
    assert_eq!(slices.len(), 2);

    // 5 文本格式逐字节对拍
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
        let actual = String::from_utf8(out).unwrap();
        let ref_str = match fmt {
            SelectTextFormat::JsonPretty => to_select_json_string_pretty(&plan.vars, &expected),
            SelectTextFormat::JsonCompact => to_select_json_string_compact(&plan.vars, &expected),
            SelectTextFormat::Xml => to_select_xml(&plan.vars, &expected),
            SelectTextFormat::Csv => to_select_csv(&plan.vars, &expected),
            SelectTextFormat::Tsv => to_select_tsv(&plan.vars, &expected),
        };
        assert_eq!(actual, ref_str, "write_row_slice mismatch for {fmt:?}");
    }

    // RSRB v1 默认 row group 逐字节对拍
    let mut slice_bin = Vec::new();
    let mut enc_s =
        SelectBinStreamEncoder::new(&plan.vars, rena_sparql::results_bin::DEFAULT_ROW_GROUP_SIZE);
    enc_s.write_header(&mut slice_bin).unwrap();
    for row in &slices {
        enc_s.push_row_slice(&mut slice_bin, row).unwrap();
    }
    enc_s.finish(&mut slice_bin).unwrap();
    assert_eq!(slice_bin, encode_select_bin(&plan.vars, &expected));

    // row_group_size=1 下全切片与 push_row/push_row_slice 混推逐字节对拍
    let mut slice_rg1 = Vec::new();
    let mut enc_rg1 = SelectBinStreamEncoder::new(&plan.vars, 1);
    enc_rg1.write_header(&mut slice_rg1).unwrap();
    for row in &slices {
        enc_rg1.push_row_slice(&mut slice_rg1, row).unwrap();
    }
    enc_rg1.finish(&mut slice_rg1).unwrap();

    let mut mixed_bin = Vec::new();
    let mut enc = SelectBinStreamEncoder::new(&plan.vars, 1);
    enc.write_header(&mut mixed_bin).unwrap();
    enc.push_row_slice(&mut mixed_bin, &slices[0]).unwrap();
    enc.push_row(&mut mixed_bin, &expected[1]).unwrap();
    enc.finish(&mut mixed_bin).unwrap();
    assert_eq!(mixed_bin, slice_rg1);
}

#[test]
fn t14_mj01_group_agg_and_topk_replacement_respect_global_memory_pool() {
    let ds = MemoryDataset::new(0);
    let mut tx = ds.begin_write().unwrap();
    for i in 0..16usize {
        let s = iri(&format!("http://ex/item/{i:02}"));
        let p = nn("http://ex/big");
        // 前 4 条先放排序较后的短串 "zzz..."，后续放排序靠前但 40 KiB 的长串 "aaa..."
        let lex = if i < 4 {
            format!("zzz{i}")
        } else {
            format!("aaa{i:02}_{}", "x".repeat(40 * 1024))
        };
        tx.insert(&Quad::triple(s, p, plain(&lex))).unwrap();
    }
    tx.commit().unwrap();

    // 1) 单组 GROUP_CONCAT + COUNT(DISTINCT) 必须持续向 GlobalQueryMemoryPool 记账并在超限时拦截
    let q_group = parse_query(
        "SELECT (GROUP_CONCAT(?big ; separator=\"|\") AS ?all) (COUNT(DISTINCT ?big) AS ?c) WHERE { ?s <http://ex/big> ?big }",
    )
    .unwrap();
    let alg_group = algebra::translate(&q_group).unwrap();
    let pool_group = Arc::new(GlobalQueryMemoryPool::new(192 * 1024));
    let _g1 = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(10),
        timeout_ms: 10_000,
        cancel: None,
        max_records: u64::MAX,
        memory_lease: pool_group.try_acquire_lease().unwrap(),
    });
    let mut s_group = open_algebra_select_stream(
        ds.default_graph().unwrap(),
        &alg_group,
        vec!["all".into(), "c".into()],
        &ExecConfig::default(),
    )
    .unwrap()
    .expect("streamable");
    let mut row = Vec::new();
    let err_group = loop {
        match s_group.next_decoded_row(&mut row) {
            Ok(true) => continue,
            Ok(false) => panic!("expected GlobalMemoryExhausted in GroupStream"),
            Err(e) => break e,
        }
    };
    assert!(
        matches!(err_group, QueryError::GlobalMemoryExhausted(_)),
        "expected GlobalMemoryExhausted, got {err_group:?}"
    );
    drop(s_group);
    drop(_g1);

    // 2) TopK ORDER BY ?big LIMIT 4：初始小堆入 4 个短串，随后被 4 个 40 KiB 长串替换顶堆，必须触发内存超限
    let q_topk =
        parse_query("SELECT ?s ?big WHERE { ?s <http://ex/big> ?big } ORDER BY ?big LIMIT 4")
            .unwrap();
    let alg_topk = algebra::translate(&q_topk).unwrap();
    let pool_topk = Arc::new(GlobalQueryMemoryPool::new(96 * 1024));
    let _g2 = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(10),
        timeout_ms: 10_000,
        cancel: None,
        max_records: u64::MAX,
        memory_lease: pool_topk.try_acquire_lease().unwrap(),
    });
    let mut s_topk = open_algebra_select_stream(
        ds.default_graph().unwrap(),
        &alg_topk,
        vec!["s".into(), "big".into()],
        &ExecConfig::default(),
    )
    .unwrap()
    .expect("streamable");
    let err_topk = loop {
        match s_topk.next_decoded_row(&mut row) {
            Ok(true) => continue,
            Ok(false) => panic!("expected GlobalMemoryExhausted in TopKStream heap replacement"),
            Err(e) => break e,
        }
    };
    assert!(
        matches!(err_topk, QueryError::GlobalMemoryExhausted(_)),
        "expected GlobalMemoryExhausted, got {err_topk:?}"
    );
}

#[test]
fn t15_mj02_empty_left_optional_minus_and_limit_zero_propagate_errors() {
    let ds = MemoryDataset::new(0);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        iri("http://ex/s1"),
        nn("http://ex/p"),
        lit("1", XSD_INT),
    ))
    .unwrap();
    tx.commit().unwrap();

    // 运行期静态错误传播：未配置 SERVICE 执行器下的空左支 OPTIONAL(Filter/Service) / 空左支 MINUS / LIMIT 0
    for (label, sql, vars) in [
        (
            "empty-left OPTIONAL SERVICE",
            "SELECT ?s ?o WHERE { ?s <http://ex/noMatch> ?x OPTIONAL { SERVICE <http://127.0.0.1:9/unconfigured> { ?s <http://ex/p> ?o } FILTER(true) } }",
            vec!["s".to_string(), "o".to_string()],
        ),
        (
            "empty-left MINUS SERVICE",
            "SELECT ?s WHERE { ?s <http://ex/noMatch> ?x MINUS { SERVICE <http://127.0.0.1:9/unconfigured> { ?s <http://ex/p> ?o } } }",
            vec!["s".to_string()],
        ),
        (
            "LIMIT 0 SERVICE",
            "SELECT ?s WHERE { SERVICE <http://127.0.0.1:9/unconfigured> { ?s <http://ex/p> ?o } } LIMIT 0",
            vec!["s".to_string()],
        ),
    ] {
        let q = parse_query(sql).unwrap();
        let alg = algebra::translate(&q).unwrap();
        let mat_err = execute_query_with_config(&ds, &alg, &ExecConfig::default())
            .expect_err(&format!("{label} materialized path should fail"));
        let mut row = Vec::new();
        let stream_err = match open_algebra_select_stream(
            ds.default_graph().unwrap(),
            &alg,
            vars,
            &ExecConfig::default(),
        ) {
            Err(e) => Some(e),
            Ok(opt_s) => {
                let mut s = opt_s.expect("streamable");
                loop {
                    match s.next_decoded_row(&mut row) {
                        Ok(true) => continue,
                        Ok(false) => break None,
                        Err(e) => break Some(e),
                    }
                }
            }
        };
        let s_err = stream_err.unwrap_or_else(|| panic!("{label} streaming path swallowed error"));
        assert_eq!(
            std::mem::discriminant(&mat_err),
            std::mem::discriminant(&s_err),
            "{label} error mismatch: mat={mat_err:?} stream={s_err:?}"
        );
    }

    // 计划期未知函数静态错误在 LIMIT 0 与空左支 OPTIONAL / MINUS 上同样严格传播 UnknownFunction
    for (label, sql, vars) in [
        (
            "LIMIT 0 unknownFn",
            "SELECT ?s WHERE { ?s <http://ex/p> ?o . FILTER(UNKNOWN_FN(?s)) } LIMIT 0",
            vec!["s".to_string()],
        ),
        (
            "empty-left OPTIONAL unknownFn",
            "SELECT ?s WHERE { ?s <http://ex/noMatch> ?x OPTIONAL { ?s <http://ex/p> ?o . FILTER(UNKNOWN_FN(?o)) } }",
            vec!["s".to_string()],
        ),
        (
            "empty-left MINUS unknownFn",
            "SELECT ?s WHERE { ?s <http://ex/noMatch> ?x MINUS { ?s <http://ex/p> ?o . FILTER(UNKNOWN_FN(?o)) } }",
            vec!["s".to_string()],
        ),
    ] {
        let q = parse_query(sql).unwrap();
        let alg = algebra::translate(&q).unwrap();
        let mat_err = execute_query_with_config(&ds, &alg, &ExecConfig::default()).unwrap_err();
        assert!(
            matches!(mat_err, QueryError::UnknownFunction(_)),
            "{label} expected UnknownFunction, got {mat_err:?}"
        );
        let s_err = open_algebra_select_stream(
            ds.default_graph().unwrap(),
            &alg,
            vars,
            &ExecConfig::default(),
        )
        .err()
        .unwrap_or_else(|| panic!("{label} expected UnknownFunction in stream"));
        assert!(
            matches!(s_err, QueryError::UnknownFunction(_)),
            "{label} stream expected UnknownFunction, got {s_err:?}"
        );
    }
}

#[test]
fn t16_mj03_group_fast_paths_account_rows_seen_and_max_records() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    for i in 1..=5i64 {
        tx.insert(&Quad::triple(
            iri(&format!("http://ex/n/{i}")),
            nn("http://ex/v"),
            lit(&i.to_string(), XSD_INT),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    let mut row = Vec::new();

    // 1) COUNT(*) 快路径必须递增 rows_seen 至 1
    let q_cnt = parse_query("SELECT (COUNT(*) AS ?c) WHERE { ?s <http://ex/v> ?v }").unwrap();
    let alg_cnt = algebra::translate(&q_cnt).unwrap();
    let mut s_cnt = open_algebra_select_stream(
        ds.default_graph().unwrap(),
        &alg_cnt,
        vec!["c".into()],
        &ExecConfig::default(),
    )
    .unwrap()
    .expect("streamable");
    assert!(s_cnt.next_decoded_row(&mut row).unwrap());
    assert!(!s_cnt.next_decoded_row(&mut row).unwrap());
    assert_eq!(s_cnt.rows_seen(), 1);

    // 2) #151 零解码聚合快路径（MIN/MAX）同样必须递增 rows_seen 至 1
    let q_fast =
        parse_query("SELECT (MIN(?v) AS ?mn) (MAX(?v) AS ?mx) WHERE { ?s <http://ex/v> ?v }")
            .unwrap();
    let alg_fast = algebra::translate(&q_fast).unwrap();
    let mut s_fast = open_algebra_select_stream(
        ds.default_graph().unwrap(),
        &alg_fast,
        vec!["mn".into(), "mx".into()],
        &ExecConfig::default(),
    )
    .unwrap()
    .expect("streamable");
    let fast_before = s_fast.rows_seen();
    assert!(s_fast.next_decoded_row(&mut row).unwrap());
    assert!(!s_fast.next_decoded_row(&mut row).unwrap());
    assert_eq!(s_fast.rows_seen(), fast_before + 1);

    // 2b) 单行 COUNT(*) 在 max_records=0 下也必须由 MaterializedStream 护栏拦截
    {
        let _g0 = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + Duration::from_secs(10),
            timeout_ms: 10_000,
            cancel: None,
            max_records: 0,
            memory_lease: None,
        });
        let mut s_cnt0 = open_algebra_select_stream(
            ds.default_graph().unwrap(),
            &alg_cnt,
            vec!["c".into()],
            &ExecConfig::default(),
        )
        .unwrap()
        .expect("streamable");
        let err0 = s_cnt0
            .next_decoded_row(&mut row)
            .expect_err("COUNT(*) fast-path must hit max_records=0");
        assert!(
            matches!(err0, QueryError::ResourceLimit(_)),
            "expected ResourceLimit on max_records=0, got {err0:?}"
        );
    }

    // 3) 两条 COUNT(*) 快路径 UNION，在 max_records=1 下必须在第 2 行触发 ResourceLimit
    let q_union = parse_query(
        "SELECT ?c WHERE { { SELECT (COUNT(*) AS ?c) WHERE { ?s <http://ex/v> ?v } } UNION { SELECT (COUNT(*) AS ?c) WHERE { ?s <http://ex/v> ?v } } }",
    )
    .unwrap();
    let alg_union = algebra::translate(&q_union).unwrap();
    let _g = set_query_guard(QueryGuard {
        deadline: WallInstant::now() + Duration::from_secs(10),
        timeout_ms: 10_000,
        cancel: None,
        max_records: 1,
        memory_lease: None,
    });
    let mut s_union = open_algebra_select_stream(
        ds.default_graph().unwrap(),
        &alg_union,
        vec!["c".into()],
        &ExecConfig::default(),
    )
    .unwrap()
    .expect("streamable");
    assert!(s_union.next_decoded_row(&mut row).unwrap());
    let err = s_union
        .next_decoded_row(&mut row)
        .expect_err("2nd fast-path row must exceed max_records=1");
    assert!(
        matches!(err, QueryError::ResourceLimit(_)),
        "expected ResourceLimit, got {err:?}"
    );
}

#[test]
fn t17_left_join_inl_direct_probe_parity_and_filter_unbound() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    let lang_en = Term::Literal(Literal {
        lexical: "hero".into(),
        datatype: None,
        lang: Some("en".into()),
        dir: None,
    });
    let lang_en_upper = Term::Literal(Literal {
        lexical: "hero".into(),
        datatype: None,
        lang: Some("EN".into()),
        dir: None,
    });
    // 链式 OPTIONAL + FILTER + 缺失谓词 + @lang 大小写 + VALUES UNDEF + 自连接 OPTIONAL { ?c :loop ?c }
    for q in [
        Quad::triple(iri("http://ex/c1"), nn("http://ex/id"), plain("id1")),
        Quad::triple(iri("http://ex/c1"), nn("http://ex/p1"), lit("10", XSD_INT)),
        Quad::triple(iri("http://ex/c1"), nn("http://ex/p1"), lit("2", XSD_INT)),
        Quad::triple(iri("http://ex/c1"), nn("http://ex/p2"), plain("m1")),
        Quad::triple(iri("http://ex/c1"), nn("http://ex/tag"), lang_en),
        Quad::triple(
            iri("http://ex/c1"),
            nn("http://ex/loop"),
            iri("http://ex/c1"),
        ),
        Quad::triple(iri("http://ex/c2"), nn("http://ex/id"), plain("id2")),
        Quad::triple(iri("http://ex/c2"), nn("http://ex/p1"), lit("3", XSD_INT)),
        Quad::triple(
            iri("http://ex/r_lang"),
            nn("http://ex/tagMatch"),
            lang_en_upper,
        ),
        Quad::triple(
            iri("http://ex/r_self"),
            nn("http://ex/loop"),
            iri("http://ex/other"),
        ),
    ] {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();

    let assert_parity = |sparql: &str, vars: &[&str]| {
        let cfg = ExecConfig::default();
        let q = parse_query(sparql).unwrap();
        let alg = algebra::translate(&q).unwrap();
        let QueryResult::Select(mat_rows) = execute_query_with_config(&ds, &alg, &cfg).unwrap()
        else {
            panic!("expected Select");
        };
        let mut s = open_algebra_select_stream(
            ds.default_graph().unwrap(),
            &alg,
            vars.iter().map(|v| (*v).to_string()).collect(),
            &cfg,
        )
        .unwrap()
        .expect("streamable");
        let mut stream_rows = Vec::new();
        let mut row = Vec::new();
        while s.next_decoded_row(&mut row).unwrap() {
            let mut b = Bindings::new();
            for (k, val_opt) in vars.iter().zip(row.iter()) {
                if let Some(val) = val_opt {
                    b.insert((*k).to_string(), val.clone());
                }
            }
            stream_rows.push(b);
        }
        let canon = |rows: &[Bindings]| -> Vec<BTreeMap<String, Term>> {
            let mut out: Vec<_> = rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<BTreeMap<_, _>>()
                })
                .collect();
            out.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
            out
        };
        assert_eq!(
            canon(&stream_rows),
            canon(&mat_rows),
            "LeftJoin INL probe parity mismatch on: {sparql}"
        );
    };

    // 1) 多段链式 OPTIONAL（含 FILTER & 缺失谓词 & FILTER(?id IN (...))）
    assert_parity(
        "SELECT ?id ?v1 ?v2 ?missing WHERE { ?c <http://ex/id> ?id . OPTIONAL { ?c <http://ex/p1> ?v1 FILTER(?v1 > 5) } OPTIONAL { ?c <http://ex/p2> ?v2 } OPTIONAL { ?c <http://ex/never> ?missing } FILTER(?id IN (\"id1\", \"id2\")) }",
        &["id", "v1", "v2", "missing"],
    );
    // 2) @lang 大小写无关左连右
    assert_parity(
        "SELECT ?c ?r WHERE { ?c <http://ex/tag> ?t OPTIONAL { ?r <http://ex/tagMatch> ?t } }",
        &["c", "r"],
    );
    // 3) VALUES ?c { UNDEF } 动态未绑定左行 + 正常左行混合
    assert_parity(
        "SELECT ?c ?v1 WHERE { VALUES ?c { UNDEF <http://ex/c1> } OPTIONAL { ?c <http://ex/p1> ?v1 } }",
        &["c", "v1"],
    );
    // 4) 同主宾自连接 OPTIONAL { ?c :loop ?c }（过滤 c2 无自环、r_self 非自环、命中 c1 自环）
    assert_parity(
        "SELECT ?c ?self WHERE { ?c <http://ex/id> ?id OPTIONAL { ?c <http://ex/loop> ?c . BIND(?c AS ?self) } }",
        &["c", "self"],
    );
    // 5) 非原生 MemoryDataset 全量回退对拍
    let mem = MemoryDataset::new(0);
    let mut mtx = mem.begin_write().unwrap();
    mtx.insert(&Quad::triple(
        iri("http://ex/m1"),
        nn("http://ex/id"),
        plain("id1"),
    ))
    .unwrap();
    mtx.insert(&Quad::triple(
        iri("http://ex/m1"),
        nn("http://ex/p1"),
        lit("9", XSD_INT),
    ))
    .unwrap();
    mtx.commit().unwrap();
    let q_mem = parse_query(
        "SELECT ?id ?v1 WHERE { ?c <http://ex/id> ?id OPTIONAL { ?c <http://ex/p1> ?v1 } }",
    )
    .unwrap();
    let alg_mem = algebra::translate(&q_mem).unwrap();
    let QueryResult::Select(m_expected) =
        execute_query_with_config(&mem, &alg_mem, &ExecConfig::default()).unwrap()
    else {
        panic!("expected Select");
    };
    let mut ms = open_algebra_select_stream(
        mem.default_graph().unwrap(),
        &alg_mem,
        vec!["id".into(), "v1".into()],
        &ExecConfig::default(),
    )
    .unwrap()
    .expect("streamable");
    let mut m_cnt = 0;
    let mut mrow = Vec::new();
    while ms.next_decoded_row(&mut mrow).unwrap() {
        m_cnt += 1;
    }
    assert_eq!(m_cnt, m_expected.len());
}
