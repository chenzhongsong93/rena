//! 批 Q2 T4：Debt #61/#54（mem p/o 起首 + NPS 扫描面）行为锁（SPQ-175~178，P1-Q2）
//!
//! ## 性质
//!
//! 本文件为**访问路径不变量锁**（ADR-Q2-4）：无论剖析裁决建/不建 by_p/by_o
//! 副视图，p/o 起首、NPS、全自由扫描的结果集语义必须逐字相等——锁先于裁决
//! 落地，若建索引则新路径由本套锁对拍兜底；不建则守方案 A 现状。
//! 时延矩阵数字见批 Q2 台账文件（探针 zz_probe_scan.rs 测后删）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-175~178（批 Q2 扫描面访问路径不变量）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(nn(s), NamedNode::new(p), nn(o))
}

/// 夹具：默认图 5 条 + 命名图 g1 2 条（交叉复用 s/p/o 值，保对拍鉴别力）
fn seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for q in [
        triple("http://ex/s1", "http://ex/p1", "http://ex/o1"),
        triple("http://ex/s1", "http://ex/p2", "http://ex/o2"),
        triple("http://ex/s2", "http://ex/p1", "http://ex/o1"),
        triple("http://ex/s2", "http://ex/p2", "http://ex/o1"),
        triple("http://ex/s3", "http://ex/p3", "http://ex/o3"),
        Quad {
            g: Some(NamedNode::new("http://ex/g1")),
            ..triple("http://ex/s4", "http://ex/p1", "http://ex/o4")
        },
        Quad {
            g: Some(NamedNode::new("http://ex/g1")),
            ..triple("http://ex/s1", "http://ex/p4", "http://ex/o1")
        },
    ] {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn select_rows(ds: &MemoryDataset, sparql: &str) -> Vec<rena_sparql::exec::Bindings> {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query(ds, &alg).unwrap() {
        QueryResult::Select(rows) => rows,
        _ => panic!("非 SELECT"),
    }
}

/// 行集 → 排序字符串集合（set 对拍；IRI 项取裸串）
fn rowset(rows: &[rena_sparql::exec::Bindings], vars: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .map(|r| {
            vars.iter()
                .map(|k| match r.get(*k) {
                    Some(Term::NamedNode(n)) => n.0.clone(),
                    other => panic!("{k} 应绑 IRI，实际 {other:?}"),
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    v.sort_unstable();
    v
}

// 覆盖:测试设计§2.2 SPQ-175（p/o 起首结果集锁：默认图 + GRAPH 命名图双视图）
#[test]
fn spq175_p_o_start_result_sets() {
    let ds = seed();
    // p 起首（默认图）
    let rows = select_rows(&ds, "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o }");
    assert_eq!(
        rowset(&rows, &["s", "o"]),
        ["http://ex/s1 http://ex/o1", "http://ex/s2 http://ex/o1"],
        "p 起首行集"
    );
    // o 起首（默认图）
    let rows = select_rows(&ds, "SELECT ?s ?p WHERE { ?s ?p <http://ex/o1> }");
    assert_eq!(
        rowset(&rows, &["s", "p"]),
        [
            "http://ex/s1 http://ex/p1",
            "http://ex/s2 http://ex/p1",
            "http://ex/s2 http://ex/p2"
        ],
        "o 起首行集"
    );
    // GRAPH 命名图 p 起首
    let rows = select_rows(
        &ds,
        "SELECT ?s ?o WHERE { GRAPH <http://ex/g1> { ?s <http://ex/p1> ?o } }",
    );
    assert_eq!(
        rowset(&rows, &["s", "o"]),
        ["http://ex/s4 http://ex/o4"],
        "命名图 p 起首行集"
    );
}

// 覆盖:测试设计§2.2 SPQ-176（NPS 结果集锁：s 绑定 / 全自由 / 逆向三形态——
// §18.5.1 NPS 语义：排除谓词集合外的 (s,o) 对）
#[test]
fn spq176_nps_result_sets() {
    let ds = seed();
    // s 绑定直向排除：<s1> !(p1) ?o → 仅 p2 臂
    let rows = select_rows(
        &ds,
        "SELECT ?o WHERE { <http://ex/s1> !(<http://ex/p1>) ?o }",
    );
    assert_eq!(rowset(&rows, &["o"]), ["http://ex/o2"], "NPS s 绑定行集");
    // 全自由直向排除：?s !(p1) ?o → 非 p1 三 quad
    let rows = select_rows(&ds, "SELECT ?s ?o WHERE { ?s !(<http://ex/p1>) ?o }");
    assert_eq!(
        rowset(&rows, &["s", "o"]),
        [
            "http://ex/s1 http://ex/o2",
            "http://ex/s2 http://ex/o1",
            "http://ex/s3 http://ex/o3"
        ],
        "NPS 全自由行集"
    );
    // 逆向排除：?x !(^p1) ?y → (o,s) 逆向对，排除 p1
    let rows = select_rows(&ds, "SELECT ?x ?y WHERE { ?x !(^<http://ex/p1>) ?y }");
    assert_eq!(
        rowset(&rows, &["x", "y"]),
        [
            "http://ex/o1 http://ex/s2",
            "http://ex/o2 http://ex/s1",
            "http://ex/o3 http://ex/s3"
        ],
        "NPS 逆向行集"
    );
}

// 覆盖:测试设计§2.2 SPQ-177（全自由扫描完备性：默认图 5 行 + GRAPH ?g 跨图 7 行
// 内容全等——访问路径换不设漏行/重行）
#[test]
fn spq177_all_free_scan_completeness() {
    let ds = seed();
    let rows = select_rows(&ds, "SELECT ?s ?p ?o WHERE { ?s ?p ?o }");
    assert_eq!(
        rowset(&rows, &["s", "p", "o"]),
        [
            "http://ex/s1 http://ex/p1 http://ex/o1",
            "http://ex/s1 http://ex/p2 http://ex/o2",
            "http://ex/s2 http://ex/p1 http://ex/o1",
            "http://ex/s2 http://ex/p2 http://ex/o1",
            "http://ex/s3 http://ex/p3 http://ex/o3"
        ],
        "默认图全自由行集"
    );
    let rows = select_rows(&ds, "SELECT ?g ?s ?o WHERE { GRAPH ?g { ?s ?p ?o } }");
    assert_eq!(rows.len(), 2, "命名图全自由行数");
    let rows = select_rows(&ds, "SELECT ?g ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } }");
    assert_eq!(
        rowset(&rows, &["g", "s", "p", "o"]),
        [
            "http://ex/g1 http://ex/s1 http://ex/p4 http://ex/o1",
            "http://ex/g1 http://ex/s4 http://ex/p1 http://ex/o4"
        ],
        "命名图全自由行集"
    );
}

// 覆盖:测试设计§2.2 SPQ-178（同结果集访问路径对拍：点查/索引路径 vs 全扫描 +
// FILTER 路径逐字同集合——建副视图后的等价性兜底锁）
#[test]
fn spq178_access_path_equivalence() {
    let ds = seed();
    // s 起首点查 vs 全扫描 FILTER
    let a = select_rows(&ds, "SELECT ?p ?o WHERE { <http://ex/s2> ?p ?o }");
    let b = select_rows(
        &ds,
        "SELECT ?p ?o WHERE { ?s ?p ?o FILTER(?s = <http://ex/s2>) }",
    );
    assert_eq!(
        rowset(&a, &["p", "o"]),
        rowset(&b, &["p", "o"]),
        "s 起首对拍"
    );
    // p 起首 vs 全扫描 FILTER
    let a = select_rows(&ds, "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o }");
    let b = select_rows(
        &ds,
        "SELECT ?s ?o WHERE { ?s ?p ?o FILTER(?p = <http://ex/p1>) }",
    );
    assert_eq!(
        rowset(&a, &["s", "o"]),
        rowset(&b, &["s", "o"]),
        "p 起首对拍"
    );
    // o 起首 vs 全扫描 FILTER
    let a = select_rows(&ds, "SELECT ?s ?p WHERE { ?s ?p <http://ex/o1> }");
    let b = select_rows(
        &ds,
        "SELECT ?s ?p WHERE { ?s ?p ?o FILTER(?o = <http://ex/o1>) }",
    );
    assert_eq!(
        rowset(&a, &["s", "p"]),
        rowset(&b, &["s", "p"]),
        "o 起首对拍"
    );
}
