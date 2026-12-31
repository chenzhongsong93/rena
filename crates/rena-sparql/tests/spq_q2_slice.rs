//! 批 Q2 T5：Debt #62（LIMIT/OFFSET 下推，row_cap 白名单线程化，ADR-Q2-5）行为锁
//! （SPQ-167~170，P1-Q2）
//!
//! ## 性质（红绿证据口径）
//!
//! 本文件为**等价性不变量锁**：row_cap 下推是零行为变化优化——结果集须与
//! 「全量物化再切片」逐字相等（无 ORDER BY 时结果序 = 扫描序 = 交付序）。
//! 红步非功能 FAIL 面；锁的价值在**防 cap 误穿减产/定序算子**（Filter/Join/
//! Union/Minus/LeftJoin/OrderBy/Group/Distinct 阻断面）——若 cap 泄漏进
//! GROUP BY 输入，COUNT 会被截断成错误小值（SPQ-169 锚可证）；若泄漏过
//! ORDER BY，排序前缀会被扫描前缀取代（同锚可证）。
//! 性能数字：q19 复测随 T7 bench 入批 Q2 台账。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-167~170（批 Q2 LIMIT/OFFSET 下推面）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, execute_query_with_config, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(nn(s), NamedNode::new(p), nn(o))
}

/// 夹具：默认图 4 条（mem 扫描序 = (s,p,o) 字典序——IRI-only 夹具下即
/// 下行断言的期望序）+ 命名图 g1 2 条（q19 union 形态用）
fn seed() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for q in [
        triple("http://ex/s1", "http://ex/p1", "http://ex/o1"),
        triple("http://ex/s1", "http://ex/p2", "http://ex/o2"),
        triple("http://ex/s2", "http://ex/p1", "http://ex/o3"),
        triple("http://ex/s3", "http://ex/p1", "http://ex/o1"),
        Quad {
            g: Some(NamedNode::new("http://ex/g1")),
            ..triple("http://ex/s9", "http://ex/p9", "http://ex/o9")
        },
        Quad {
            g: Some(NamedNode::new("http://ex/g2")),
            ..triple("http://ex/s8", "http://ex/p8", "http://ex/o8")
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

/// 提取单列 IRI 词法序（保序断言——Slice 语义是保序截取，非集合）
fn col<'a>(rows: &'a [rena_sparql::exec::Bindings], var: &str) -> Vec<&'a str> {
    rows.iter()
        .map(|r| match r.get(var) {
            Some(Term::NamedNode(n)) => n.0.as_str(),
            Some(Term::Literal(l)) => l.lexical.as_str(),
            other => panic!("{var} 应绑定，实际 {other:?}"),
        })
        .collect()
}

// 覆盖:测试设计§2.2 SPQ-167（LIMIT 无 ORDER BY 早停等值：截断 = 扫描序前缀——
// LIMIT/OFFSET/LIMIT+OFFSET/LIMIT 0/超限四形态逐字锚）
#[test]
fn spq167_limit_prefix_equivalence() {
    let ds = seed();
    // LIMIT 2 → 扫描序前 2 行
    let rows = select_rows(&ds, "SELECT ?s WHERE { ?s ?p ?o } LIMIT 2");
    assert_eq!(col(&rows, "s"), ["http://ex/s1", "http://ex/s1"]);
    // OFFSET 1 LIMIT 2 → 第 2..4 行
    let rows = select_rows(&ds, "SELECT ?s WHERE { ?s ?p ?o } OFFSET 1 LIMIT 2");
    assert_eq!(col(&rows, "s"), ["http://ex/s1", "http://ex/s2"]);
    // OFFSET 3 → 末行
    let rows = select_rows(&ds, "SELECT ?s WHERE { ?s ?p ?o } OFFSET 3");
    assert_eq!(col(&rows, "s"), ["http://ex/s3"]);
    // LIMIT 0 / 超限
    let rows = select_rows(&ds, "SELECT ?s WHERE { ?s ?p ?o } LIMIT 0");
    assert!(rows.is_empty(), "LIMIT 0 恒空");
    let rows = select_rows(&ds, "SELECT ?s WHERE { ?s ?p ?o } LIMIT 99");
    assert_eq!(rows.len(), 4, "LIMIT 超结果集 = 全量");
}

// 覆盖:测试设计§2.2 SPQ-168（cap 穿透 1:1 算子链：Project/Extend(BIND)/Reduced +
// Slice 叠加合流——嵌套子查询双 LIMIT 取 min、内层 LIMIT 语义不被外层穿透破坏、
// VALUES 叶截断）
#[test]
fn spq168_cap_passthrough_chain() {
    let ds = seed();
    // Project 非 * + Extend(BIND) 透传：LIMIT 2 行上 BIND 正常求值
    // （STR(?s)——IRI 取词法串；?s 为 IRI，字符串函数须先 STR）
    let rows = select_rows(&ds, "SELECT ?s (STR(?s) AS ?n) WHERE { ?s ?p ?o } LIMIT 2");
    assert_eq!(col(&rows, "s"), ["http://ex/s1", "http://ex/s1"]);
    assert_eq!(
        col(&rows, "n"),
        ["http://ex/s1", "http://ex/s1"],
        "BIND 列在截断行上求值"
    );
    // Slice 叠加：外层 LIMIT 1 ∧ 内层 LIMIT 3 → min=1
    let rows = select_rows(
        &ds,
        "SELECT ?s WHERE { { SELECT ?s WHERE { ?s ?p ?o } LIMIT 3 } } LIMIT 1",
    );
    assert_eq!(col(&rows, "s"), ["http://ex/s1"]);
    // 内层 LIMIT 2 ∧ 外层 LIMIT 5 → 内层语义保（2 行）
    let rows = select_rows(
        &ds,
        "SELECT ?s WHERE { { SELECT ?s WHERE { ?s ?p ?o } LIMIT 2 } } LIMIT 5",
    );
    assert_eq!(col(&rows, "s"), ["http://ex/s1", "http://ex/s1"]);
    // VALUES 叶截断
    let rows = select_rows(&ds, "SELECT ?x WHERE { VALUES ?x { 1 2 3 4 } } LIMIT 2");
    assert_eq!(col(&rows, "x"), ["1", "2"]);
}

// 覆盖:测试设计§2.2 SPQ-169（减产/定序算子阻断面：ORDER BY 保序（排序前缀 ≠
// 扫描前缀可证 cap 未泄漏）、GROUP BY 计数完整（cap 泄漏进聚合输入会截断
// COUNT——最强反证锚）、FILTER/DISTINCT/UNION/JOIN 逐字等值）
#[test]
fn spq169_reducing_operators_block_cap() {
    let ds = seed();
    // ORDER BY DESC 阻断：top-2 按值序 [o3, o2]——若 cap=2 泄漏进扫描，
    // 输入截断为前两行 [o1, o2]，排序产出 [o2, o1]（反证可鉴）
    let rows = select_rows(
        &ds,
        "SELECT ?o WHERE { ?s ?p ?o } ORDER BY DESC(?o) LIMIT 2",
    );
    assert_eq!(
        col(&rows, "o"),
        ["http://ex/o3", "http://ex/o2"],
        "ORDER BY 保序"
    );
    // GROUP BY 计数完整：cap 泄漏进聚合输入会把 COUNT 截断为 1
    let rows = select_rows(&ds, "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o } LIMIT 1");
    assert_eq!(col(&rows, "c"), ["4"], "聚合输入不被截断");
    // FILTER 阻断：先过滤后切片（?s != s1 后首行 = s2）
    let rows = select_rows(
        &ds,
        "SELECT ?s WHERE { ?s ?p ?o FILTER(?s != <http://ex/s1>) } LIMIT 1",
    );
    assert_eq!(col(&rows, "s"), ["http://ex/s2"], "FILTER 后切片");
    // DISTINCT 阻断：去重后取前 2（p1, p2 全保留）
    let rows = select_rows(&ds, "SELECT DISTINCT ?p WHERE { ?s ?p ?o } LIMIT 2");
    assert_eq!(
        col(&rows, "p"),
        ["http://ex/p1", "http://ex/p2"],
        "DISTINCT 后切片"
    );
    // UNION 阻断：左支 3 行 + 右支 1 行拼接后切片
    let rows = select_rows(
        &ds,
        "SELECT ?s WHERE { { ?s <http://ex/p1> ?o } UNION { ?s <http://ex/p2> ?o } } LIMIT 2",
    );
    assert_eq!(
        col(&rows, "s"),
        ["http://ex/s1", "http://ex/s2"],
        "UNION 后切片"
    );
    // JOIN 阻断：两模式 join 后切片（左支全量参与 join——cap 泄漏会丢 join 伙伴）
    let rows = select_rows(
        &ds,
        "SELECT ?s ?o WHERE { ?s <http://ex/p1> ?o . ?s2 <http://ex/p2> ?o2 } LIMIT 2",
    );
    assert_eq!(
        col(&rows, "s"),
        ["http://ex/s1", "http://ex/s2"],
        "JOIN 后切片（左支完整）"
    );
}

// 覆盖:测试设计§2.2 SPQ-170（q19 形态端到端：union 开态 `SELECT * {?s ?p ?o}
// LIMIT 1`——默认图∪命名图视图截断恰 1 行；union 关态同形 1 行；无 LIMIT 全量
// 对拍——批 L T6 q19_ping_fallback 形态的库级行为锚）
#[test]
fn spq170_q19_shape_union_end_to_end() {
    let ds = seed();
    let q = parse_query("SELECT * WHERE { ?s ?p ?o } LIMIT 1").unwrap();
    let alg = algebra::translate(&q).unwrap();
    // union 开态：LIMIT 1 恰 1 行（视图 = 默认 4 + 命名 2 = 6 行的前缀）
    let res = execute_query_with_config(
        &ds,
        &alg,
        &ExecConfig {
            union_default: true,
            ..Default::default()
        },
    )
    .unwrap();
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 1, "union 开态 LIMIT 1 恰一行");
    // union 开态无 LIMIT 对拍：6 行（视图去重——6 条物理 quad 互异）
    let q2 = parse_query("SELECT * WHERE { ?s ?p ?o }").unwrap();
    let alg2 = algebra::translate(&q2).unwrap();
    let res = execute_query_with_config(
        &ds,
        &alg2,
        &ExecConfig {
            union_default: true,
            ..Default::default()
        },
    )
    .unwrap();
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 6, "union 开态全量 6 行");
    // union 关态：LIMIT 1 → 1 行（默认图前缀）；全量 4 行
    let res = execute_query(&ds, &alg).unwrap();
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 1, "union 关态 LIMIT 1 恰一行");
    let res = execute_query(&ds, &alg2).unwrap();
    let QueryResult::Select(rows) = res else {
        panic!("expected Select")
    };
    assert_eq!(rows.len(), 4, "union 关态全量 4 行");
}
