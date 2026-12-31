//! SPARQL 全形态 CLI 回归（批 D T8 新增）。
//!
//! 库内直调链路（非 HTTP）：parse_query → algebra::translate → execute_algebra。
//! 9 个回归测试覆盖：SELECT BGP / FILTER / ASK / CONSTRUCT / GRAPH 命名图 /
//! OPTIONAL / UNION / 属性路径 / GROUP BY 聚合。
//! 夹具与 integration.rs 同源（小说本体命名空间），默认走 MemoryDataset，
//! GRAPH 命名图用例走 DiskDataset（与 INT-006 同引擎）。

use rena_rdf::parser::{trig::TriGParser, turtle::TurtleParser, RdfParser};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra, Bindings};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, DiskDataset, MemoryDataset, WriteTx};

/// 小说本体命名空间（与 integration.rs 夹具一致）
const NS: &str = "http://ex.org/";

/// 回归夹具：三个 Character（裴澈→林溪→小满 链式 knows）+ 一个 Place。
/// 裴澈挂 :nick（OPTIONAL 测试用：有人有 nick 有人没有）。
const FIXTURE_TTL: &str = "@prefix : <http://ex.org/> .\n\
:裴澈 a :Character ; :name \"裴澈\" ; :nick \"小裴\" ; :knows :林溪 .\n\
:林溪 a :Character ; :name \"林溪\" ; :knows :小满 .\n\
:小满 a :Character ; :name \"小满\" .\n\
:青石巷 a :Place ; :name \"青石巷\" .\n";

/// 解析 Turtle 夹具写入 Dataset 默认图并 commit
fn load_turtle<D: Dataset>(ds: &D, bytes: &[u8]) {
    let mut tx = ds.begin_write().expect("begin_write");
    for res in TurtleParser.parse(bytes) {
        let q: Quad = res.expect("parse quad");
        let _ = tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
}

/// MemoryDataset + 默认夹具
fn setup() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    load_turtle(&ds, FIXTURE_TTL.as_bytes());
    ds
}

/// 查询辅助：parse_query → translate → execute_algebra
fn run<D: Dataset>(ds: &D, sparql: &str) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse_query");
    let alg = algebra::translate(&q).expect("translate");
    execute_algebra(ds, &alg).expect("execute_algebra")
}

/// 行中某变量是否为指定 IRI
fn is_iri(row: &Bindings, var: &str, iri: &str) -> bool {
    matches!(row.get(var), Some(Term::NamedNode(n)) if n.0 == iri)
}

/// 行中某变量是否为指定字面量 lexical
fn is_lit(row: &Bindings, var: &str, lexical: &str) -> bool {
    matches!(row.get(var), Some(Term::Literal(l)) if l.lexical == lexical)
}

// 覆盖:批 D 回归（SELECT BGP 三模式 join，INT-001 形态等价）
#[test]
fn regression_select_bgp() {
    let ds = setup();
    let rows = run(
        &ds,
        &format!("PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ ?s a :Character . ?s :name ?name }}"),
    );
    assert_eq!(rows.len(), 3, "三个 Character 应三行: {rows:?}");
    assert!(rows.iter().any(|r| is_iri(r, "s", &format!("{NS}裴澈"))));
    assert!(rows.iter().any(|r| is_iri(r, "s", &format!("{NS}林溪"))));
    assert!(rows.iter().any(|r| is_iri(r, "s", &format!("{NS}小满"))));
}

// 覆盖:批 D 回归（FILTER 字面量相等过滤，INT-002 形态等价）
#[test]
fn regression_filter() {
    let ds = setup();
    let rows = run(
        &ds,
        &format!(
            "PREFIX : <{NS}>\nSELECT ?s WHERE {{ ?s :name ?name . FILTER(?name = \"林溪\") }}"
        ),
    );
    assert_eq!(rows.len(), 1, "FILTER 应只留林溪: {rows:?}");
    assert!(is_iri(&rows[0], "s", &format!("{NS}林溪")));
}

// 覆盖:批 D 回归（ASK 实查，INT-005 转通过）
#[test]
fn regression_ask() {
    let ds = setup();
    let hit = run(
        &ds,
        &format!("PREFIX : <{NS}>\nASK WHERE {{ ?s a :Character }}"),
    );
    assert!(!hit.is_empty(), "ASK 有数据应非空行");
    let miss = run(
        &ds,
        &format!("PREFIX : <{NS}>\nASK WHERE {{ ?s a :NonExistent }}"),
    );
    assert!(miss.is_empty(), "ASK 不存在类型应空行");
}

// 覆盖:批 D 回归（CONSTRUCT 模板实例化，INT-005 转通过）
#[test]
fn regression_construct() {
    let ds = setup();
    let q = parse_query(&format!(
        "PREFIX : <{NS}>\nCONSTRUCT {{ ?s a :Character }} WHERE {{ ?s a :Character }}"
    ))
    .expect("parse_query CONSTRUCT");
    let alg = algebra::translate(&q).expect("translate");
    let rows = execute_algebra(&ds, &alg).expect("execute");
    let quads = rena_sparql::results::construct_to_quads(&alg, &rows);
    assert_eq!(quads.len(), 3, "CONSTRUCT 应产出 3 个类型 quad: {quads:?}");
    assert!(
        quads
            .iter()
            .any(|q| q.s == Term::NamedNode(NamedNode::new(format!("{NS}裴澈")))),
        "应含裴澈类型 quad: {quads:?}"
    );
}

// 覆盖:批 D 回归（GRAPH 命名图实查，INT-006 转通过；DiskDataset 同引擎）
#[test]
fn regression_graph_named() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    let trig = format!(
        "@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n:g1 {{\n  :林溪 a :Character ; :name \"林溪\" .\n}}\n"
    );
    let mut tx = ds.begin_write().expect("begin_write");
    for res in TriGParser.parse(trig.as_bytes()) {
        let q: Quad = res.expect("parse quad");
        let _ = tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");

    let rows = run(
        &ds,
        &format!(
            "PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ GRAPH :g1 {{ ?s a :Character . ?s :name ?name }} }}"
        ),
    );
    assert_eq!(rows.len(), 1, "GRAPH :g1 只应命中林溪: {rows:?}");
    assert!(is_iri(&rows[0], "s", &format!("{NS}林溪")));
    assert!(is_lit(&rows[0], "name", "林溪"));
    assert!(
        !rows.iter().any(|r| format!("{:?}", r).contains("裴澈")),
        "GRAPH :g1 不得含默认图裴澈: {rows:?}"
    );
}

// 覆盖:批 D 回归（OPTIONAL LeftJoin：未匹配行保留且变量不绑定）
#[test]
fn regression_optional() {
    let ds = setup();
    let rows = run(
        &ds,
        &format!(
            "PREFIX : <{NS}>\nSELECT ?s ?nick WHERE {{ ?s a :Character . OPTIONAL {{ ?s :nick ?nick }} }}"
        ),
    );
    assert_eq!(rows.len(), 3, "OPTIONAL 保留全部左行: {rows:?}");
    // 裴澈有 nick，林溪/小满没有（LeftJoin 未匹配不绑定 nick）
    let peiche = rows
        .iter()
        .find(|r| is_iri(r, "s", &format!("{NS}裴澈")))
        .expect("裴澈行");
    assert!(is_lit(peiche, "nick", "小裴"), "裴澈应有 nick: {peiche:?}");
    let linxi = rows
        .iter()
        .find(|r| is_iri(r, "s", &format!("{NS}林溪")))
        .expect("林溪行");
    assert!(linxi.get("nick").is_none(), "林溪应无 nick 绑定: {linxi:?}");
}

// 覆盖:批 D 回归（UNION 双支并集：Character 3 + Place 1 = 4 行）
#[test]
fn regression_union() {
    let ds = setup();
    let rows = run(
        &ds,
        &format!(
            "PREFIX : <{NS}>\nSELECT ?s WHERE {{ {{ ?s a :Character }} UNION {{ ?s a :Place }} }}"
        ),
    );
    assert_eq!(rows.len(), 4, "UNION 应为 3+1=4 行: {rows:?}");
    assert!(rows.iter().any(|r| is_iri(r, "s", &format!("{NS}青石巷"))));
}

// 覆盖:批 D 回归（属性路径 :knows+ 传递闭包：裴澈达林溪/小满）
#[test]
fn regression_property_path() {
    let ds = setup();
    let rows = run(
        &ds,
        &format!("PREFIX : <{NS}>\nSELECT ?y WHERE {{ :裴澈 :knows+ ?y }}"),
    );
    assert_eq!(rows.len(), 2, "knows+ 应达 2 人: {rows:?}");
    assert!(rows.iter().any(|r| is_iri(r, "y", &format!("{NS}林溪"))));
    assert!(rows.iter().any(|r| is_iri(r, "y", &format!("{NS}小满"))));
}

// 覆盖:批 D 回归（GROUP BY + COUNT 聚合：按类型分组计数）
#[test]
fn regression_group_by_agg() {
    let ds = setup();
    let rows = run(
        &ds,
        &format!(
            "PREFIX : <{NS}>\nSELECT ?type (COUNT(?s) AS ?c) WHERE {{ ?s a ?type }} GROUP BY ?type"
        ),
    );
    assert_eq!(rows.len(), 2, "按类型分组应两行: {rows:?}");
    let count_of = |iri: &str| -> Option<String> {
        rows.iter()
            .find(|r| is_iri(r, "type", iri))
            .and_then(|r| match r.get("c") {
                Some(Term::Literal(l)) => Some(l.lexical.clone()),
                _ => None,
            })
    };
    assert_eq!(
        count_of(&format!("{NS}Character")),
        Some("3".to_string()),
        "Character 组 COUNT=3: {rows:?}"
    );
    assert_eq!(
        count_of(&format!("{NS}Place")),
        Some("1".to_string()),
        "Place 组 COUNT=1: {rows:?}"
    );
}
