//! Issue `#212` (`RENA-QUERY-I212-03..04`)：`DISTINCT` 早半连接护栏、共享属性 Path D
//! `@lang`/`TripleTerm` 回退、`DistinctTopK` 代表行替换与堆压缩及 `TrackingGraph` OCC 回归锁。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use rena_sparql::algebra::{self, GraphName};
use rena_sparql::exec::{
    execute_query, explain_analyze, explain_plan, Bindings, ExecConfig, QueryResult,
};
use rena_sparql::parser::{parse_query, parse_update};
use rena_sparql::update::execute_update_with_hook;
use rena_storage::{Dataset, DiskDataset, Graph, StorageError, TenantId, WriteTx};
use std::cell::RefCell;
use std::sync::Arc;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const EX: &str = "http://example.org/";
const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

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

fn seed_disk(quads: &[Quad]) -> (tempfile::TempDir, DiskDataset) {
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = disk.begin_write().unwrap();
    for q in quads {
        tx.insert(q).unwrap();
    }
    tx.commit().unwrap();
    (dir, disk)
}

#[test]
fn distinct_semi_positive_and_negative_guards() {
    let p_feat = format!("{EX}productFeature");
    let p_num = format!("{EX}num");
    let prod1 = format!("{EX}P1");
    let quads = vec![
        triple_q(iri(&prod1), &p_feat, iri(&format!("{EX}F1"))),
        triple_q(iri(&format!("{EX}P2")), &p_feat, iri(&format!("{EX}F1"))),
        triple_q(iri(&format!("{EX}P2")), RDFS_LABEL, str_lit("p2")),
        triple_q(iri(&format!("{EX}P2")), &p_num, int_lit(10)),
        triple_q(iri(&prod1), &p_num, int_lit(10)),
        Quad {
            s: iri(&format!("{EX}P2")),
            p: nn(&p_feat),
            o: iri(&format!("{EX}F1")),
            g: Some(nn(&format!("{EX}g1"))),
        },
        Quad {
            s: iri(&prod1),
            p: nn(&p_feat),
            o: iri(&format!("{EX}F1")),
            g: Some(nn(&format!("{EX}g1"))),
        },
    ];
    let (_dir, disk) = seed_disk(&quads);

    let q_pos = format!(
        "SELECT DISTINCT ?p ?label WHERE {{ \
            ?p <{RDFS_LABEL}> ?label . \
            FILTER (<{prod1}> != ?p) \
            <{prod1}> <{p_feat}> ?pf . \
            ?p <{p_feat}> ?pf . \
            <{prod1}> <{p_num}> ?orig . \
            ?p <{p_num}> ?sim . \
            FILTER (?sim < (?orig + 5) && ?sim > (?orig - 5)) \
        }} ORDER BY ?label ?p LIMIT 5"
    );
    let alg_pos = algebra::translate(&parse_query(&q_pos).unwrap()).unwrap();
    let plan_pos = explain_plan(&disk, &alg_pos, &ExecConfig::default()).unwrap();
    assert!(
        plan_pos.contains("SemiJoin"),
        "expected SemiJoin in plan:\n{plan_pos}"
    );
    assert_ordered_eq(&disk, &q_pos, &["p", "label"]);

    let neg_queries = [
        format!(
            "SELECT DISTINCT ?p ?label WHERE {{ GRAPH <{EX}g1> {{ ?p <{RDFS_LABEL}> ?label . <{prod1}> <{p_feat}> ?pf . ?p <{p_feat}> ?pf }} }}"
        ),
        format!(
            "SELECT DISTINCT ?p ?label WHERE {{ ?p <{RDFS_LABEL}> ?label . <{prod1}> <{p_feat}> ?pf . ?p <{p_feat}> ?pf . FILTER (BOUND(?pf)) }}"
        ),
        format!(
            "SELECT DISTINCT ?p ?label WHERE {{ ?p <{RDFS_LABEL}> ?label . <{prod1}> <{p_feat}> ?pf . ?p <{p_feat}> ?pf . FILTER EXISTS {{ ?p <{p_num}> ?n }} }}"
        ),
        format!(
            "SELECT DISTINCT ?p ?label WHERE {{ ?p <{RDFS_LABEL}> ?label . _:b <{p_feat}> ?pf . ?p <{p_feat}> ?pf }}"
        ),
        format!(
            "SELECT DISTINCT ?p ?y WHERE {{ ?p <{RDFS_LABEL}> ?label . BIND(CONCAT(?label, \"x\") AS ?y) <{prod1}> <{p_feat}> ?pf . ?p <{p_feat}> ?pf }}"
        ),
        format!(
            "SELECT DISTINCT ?p WHERE {{ ?a <{p_feat}> ?pf . ?p <{p_feat}> ?pf }}"
        ),
    ];
    for nq in &neg_queries {
        assert_unordered_eq(&disk, nq);
    }

    // BSBM_E10 形态负控：多跳非共享属性分量（?offer -> ?v -> <DE>）严禁抽离为 SemiJoin（防全表 RightKeyTable 回归）
    let q_e10 = format!(
        "SELECT DISTINCT ?offer ?price WHERE {{ \
            ?offer <{EX}product> <{prod1}> ; \
                   <{EX}vendor> ?v ; \
                   <{EX}deliveryDays> ?d ; \
                   <{EX}price> ?price . \
            ?v <{EX}country> <{EX}DE> . \
            FILTER (?d <= 3) \
        }} ORDER BY ?price ?offer LIMIT 10"
    );
    let alg_e10 = algebra::translate(&parse_query(&q_e10).unwrap()).unwrap();
    let plan_e10 = explain_plan(&disk, &alg_e10, &ExecConfig::default()).unwrap();
    assert!(
        !plan_e10.contains("SemiJoin"),
        "BSBM_E10 shape must stay in core for CBO INL, got:\n{plan_e10}"
    );
    assert_ordered_eq(&disk, &q_e10, &["offer", "price"]);
}

#[test]
fn path_d_lang_triple_term_fallback_and_distinct_topk_compaction() {
    let p_feat = format!("{EX}feat");
    let mut quads = vec![
        triple_q(iri(&format!("{EX}C")), &p_feat, iri(&format!("{EX}F1"))),
        triple_q(iri(&format!("{EX}X1")), &p_feat, iri(&format!("{EX}F1"))),
        triple_q(
            Term::Triple(Arc::new(TripleTerm::new(
                iri(&format!("{EX}ts")),
                nn(&format!("{EX}tp")),
                lang_lit("hi", "EN"),
            ))),
            &p_feat,
            iri(&format!("{EX}F1")),
        ),
        triple_q(iri(&format!("{EX}X1")), RDFS_LABEL, lang_lit("foo", "en")),
        triple_q(iri(&format!("{EX}X2")), RDFS_LABEL, lang_lit("foo", "EN")),
    ];
    for i in 0..90 {
        let s = iri(&format!("{EX}L{i:03}"));
        quads.push(triple_q(
            s.clone(),
            RDFS_LABEL,
            lang_lit(&format!("val-{i:03}"), "zz"),
        ));
        quads.push(triple_q(s, &p_feat, iri(&format!("{EX}F1"))));
    }
    let (_dir, disk) = seed_disk(&quads);

    let q_tt = format!("SELECT DISTINCT ?x WHERE {{ ?x <{p_feat}> ?f . <{EX}C> <{p_feat}> ?f }}");
    assert_unordered_eq(&disk, &q_tt);

    let q_lang_topk = format!(
        "SELECT DISTINCT ?label WHERE {{ ?s <{RDFS_LABEL}> ?label }} ORDER BY LANG(?label) ?label LIMIT 3"
    );
    let r = assert_ordered_eq(&disk, &q_lang_topk, &["label"]);
    assert_eq!(r.len(), 3);
    assert!(r
        .iter()
        .any(|b| b.get("label") == Some(&lang_lit("foo", "EN"))));
    assert!(!r
        .iter()
        .any(|b| b.get("label") == Some(&lang_lit("foo", "en"))));
}

#[test]
fn tracking_graph_group_count_records_occ_pattern() {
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
            Ok(self
                .stale_graph
                .borrow_mut()
                .take()
                .unwrap_or(self.disk.default_graph()?))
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
            rs: &rena_storage::ReadPatternSet,
        ) -> bool {
            self.disk.has_write_conflict_since(since_txid, rs)
        }
        fn tx_base_graph(&self, tx: &Self::Tx) -> Option<Self::G> {
            self.disk.tx_base_graph(tx)
        }
        fn prepare_write_batch(
            &self,
            t: rena_storage::GraphTarget,
            d: &[Quad],
            i: &[Quad],
        ) -> Result<rena_storage::PreparedWriteBatch, StorageError> {
            self.disk.prepare_write_batch(t, d, i)
        }
        fn is_write_gate_busy(&self) -> bool {
            self.disk.is_write_gate_busy()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 0).unwrap();
    {
        let mut tx = disk.begin_write().unwrap();
        tx.insert(&triple_q(
            iri(&format!("{EX}s1")),
            RDF_TYPE,
            iri(&format!("{EX}T1")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let old_snap = disk.default_graph().unwrap();
    {
        let mut tx = disk.begin_write().unwrap();
        tx.insert(&triple_q(
            iri(&format!("{EX}s2")),
            RDF_TYPE,
            iri(&format!("{EX}T2")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let wrapper = OlderReadFirstDisk {
        disk,
        stale_graph: RefCell::new(Some(old_snap)),
    };
    let upd = parse_update(&format!(
        "INSERT {{ ?pt <{EX}seenCount> ?cnt }} WHERE {{ SELECT ?pt (COUNT(?p) AS ?cnt) WHERE {{ ?p <{RDF_TYPE}> ?pt }} GROUP BY ?pt ORDER BY DESC(?cnt) ?pt LIMIT 5 }}"
    )).unwrap();
    let mut ins_seen = Vec::new();
    execute_update_with_hook(&wrapper, &upd, &mut |_, _, ins| {
        ins_seen.extend_from_slice(ins);
        Ok(())
    })
    .unwrap();
    assert!(
        ins_seen
            .iter()
            .any(|q| q.o == int_lit(1) && q.s == iri(&format!("{EX}T2"))),
        "TrackingGraph::group_count_by_pred_object 必须捕获并发写入并重物化 T2: {ins_seen:?}"
    );
}

#[test]
fn t_dyn_range_rejects_triple_term_left_anchor_m1() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 0).unwrap();
    let mut tx = ds.begin_write().unwrap();
    let tt_match = Term::Triple(Arc::new(TripleTerm {
        s: Box::new(iri(&format!("{EX}r"))),
        p: nn(&format!("{EX}q")),
        o: Box::new(int_lit(5)),
    }));
    // <S> <ex:a> <<( <ex:r> <ex:q> 5 )>>  (STRLEN("http://example.org/a") == 20)
    // <T> <ex:price> 3  (3 < 20, 但 != 5, 绝不可覆写 ?sim=5)
    // <T> <ex:price> 5  (5 < 20, == 5, 唯一合法命中)
    tx.insert(&triple_q(
        iri(&format!("{EX}S")),
        &format!("{EX}a"),
        tt_match,
    ))
    .unwrap();
    tx.insert(&triple_q(
        iri(&format!("{EX}T")),
        &format!("{EX}price"),
        int_lit(3),
    ))
    .unwrap();
    tx.insert(&triple_q(
        iri(&format!("{EX}T")),
        &format!("{EX}price"),
        int_lit(5),
    ))
    .unwrap();
    tx.commit().unwrap();

    // Case 1: 嵌套变量 ?sim 与右支宾语同名（防覆写与漏等值校验）
    let q_obj = format!(
        "SELECT ?orig ?sim WHERE {{ <{EX}S> ?orig <<( <{EX}r> <{EX}q> ?sim )>> . <{EX}T> <{EX}price> ?sim . FILTER (?sim < STRLEN(STR(?orig))) }}"
    );
    let alg_obj = algebra::translate(&parse_query(&q_obj).unwrap()).unwrap();
    let plan_obj = explain_plan(&ds, &alg_obj, &ExecConfig::default()).unwrap();
    assert!(
        !plan_obj.contains("DynRangeScan"),
        "含 TripleTerm 左锚点禁止走 DynRangeScan: {plan_obj}"
    );
    let got_obj = opt_exec_select(&ds, &q_obj);
    let raw_obj = raw_exec(&ds, &q_obj);
    assert_eq!(got_obj.len(), 1, "仅允许 ?sim=5 命中，got={got_obj:?}");
    assert_eq!(
        sort_bindings(got_obj),
        sort_bindings(raw_obj),
        "TripleTerm 左锚点优化结果必须与 raw_exec 完全一致"
    );

    // Case 2: 嵌套变量 ?s 与右支主语同名（防 left_s_slot 误判为 None 退化笛卡尔积）
    let tt_subj = Term::Triple(Arc::new(TripleTerm {
        s: Box::new(iri(&format!("{EX}T"))),
        p: nn(&format!("{EX}q")),
        o: Box::new(iri(&format!("{EX}r"))),
    }));
    let mut tx2 = ds.begin_write().unwrap();
    tx2.insert(&triple_q(
        iri(&format!("{EX}S2")),
        &format!("{EX}a"),
        tt_subj,
    ))
    .unwrap();
    tx2.insert(&triple_q(
        iri(&format!("{EX}U")),
        &format!("{EX}price"),
        int_lit(2),
    ))
    .unwrap();
    tx2.commit().unwrap();

    let q_subj = format!(
        "SELECT ?orig ?s ?val WHERE {{ <{EX}S2> ?orig <<( ?s <{EX}q> <{EX}r> )>> . ?s <{EX}price> ?val . FILTER (?val < STRLEN(STR(?orig))) }}"
    );
    let alg_subj = algebra::translate(&parse_query(&q_subj).unwrap()).unwrap();
    let plan_subj = explain_plan(&ds, &alg_subj, &ExecConfig::default()).unwrap();
    assert!(
        !plan_subj.contains("DynRangeScan"),
        "含 TripleTerm ?s 左锚点禁止走 DynRangeScan: {plan_subj}"
    );
    let got_subj = opt_exec_select(&ds, &q_subj);
    let raw_subj = raw_exec(&ds, &q_subj);
    assert_eq!(
        sort_bindings(got_subj.clone()),
        sort_bindings(raw_subj),
        "TripleTerm ?s 同名左锚点必须与 raw_exec 完全一致"
    );
    assert_eq!(
        got_subj.len(),
        2,
        "仅允许 <T> 的 3 与 5 命中，got={got_subj:?}"
    );
    assert!(
        got_subj
            .iter()
            .all(|r| r.get("s") == Some(&iri(&format!("{EX}T")))),
        "不得混入 <U> 笛卡尔积行: {got_subj:?}"
    );
}
