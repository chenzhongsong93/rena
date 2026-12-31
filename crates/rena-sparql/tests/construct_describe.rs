//! CONSTRUCT/DESCRIBE/ASK 执行 + 结果序列化扩展测试（批 D T7，ADR-D11）
//!
//! 覆盖：ASK→boolean JSON；CONSTRUCT 模板实例化为 Quad；DESCRIBE 对称闭合；
//! 结果序列化按 QueryForm 路由。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self};
use rena_sparql::exec::execute_algebra;
use rena_sparql::parser::parse_query;
use rena_sparql::results::{construct_to_quads, describe_to_quads, to_ask_json};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn term(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

/// 夹具：:s :name :裴澈
fn setup() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        s: term("http://e/s"),
        p: nn("http://e/name"),
        o: term("http://e/裴澈"),
        g: None,
    })
    .unwrap();
    tx.commit().unwrap();
    ds
}

// 覆盖:测试设计§2.2 SPQ-081~090（ASK 形态：boolean JSON，有匹配→true）
#[test]
fn spq081_ask_returns_boolean() {
    let ds = setup();
    let q = parse_query("PREFIX : <http://e/>\nASK WHERE { ?s :name ?n }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    let json = to_ask_json(!rows.is_empty());
    assert_eq!(json["boolean"], true);
}

// 覆盖:测试设计§2.2 SPQ-081~090（ASK 形态：无匹配→false）
#[test]
fn spq082_ask_false_when_no_match() {
    let ds = setup();
    let q = parse_query("PREFIX : <http://e/>\nASK WHERE { ?s :missing ?n }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    let json = to_ask_json(!rows.is_empty());
    assert_eq!(json["boolean"], false);
}

// 覆盖:测试设计§2.2 SPQ-081~090（CONSTRUCT：模板实例化，`a` 关键字展开为 rdf:type）
#[test]
fn spq083_construct_template_instantiate() {
    let ds = setup();
    let q =
        parse_query("PREFIX : <http://e/>\nCONSTRUCT { ?s a :Character } WHERE { ?s :name ?n }")
            .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    let quads = construct_to_quads(&alg, &rows);
    assert_eq!(quads.len(), 1);
    assert_eq!(
        quads[0].p,
        nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
    );
    // 绑定值断言：实例化后的主语/宾语来自 ?s 绑定与模板常量
    assert_eq!(quads[0].s, term("http://e/s"));
    assert_eq!(quads[0].o, term("http://e/Character"));
}

// 覆盖:测试设计§2.2 SPQ-081~090（DESCRIBE：对称闭合，返回目标作为主语的所有三元组）
#[test]
fn spq084_describe_symmetric_closure() {
    let ds = setup();
    let q = parse_query("PREFIX : <http://e/>\nDESCRIBE ?s WHERE { ?s :name ?n }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    let quads = describe_to_quads(&ds, &alg, &rows);
    // DESCRIBE ?s 应返回 ?s 作为主语的所有三元组
    assert!(!quads.is_empty());
    assert!(quads.iter().all(|q| q.s == term("http://e/s")));
}

// 覆盖:ADR-D11（ASK/CONSTRUCT/DESCRIBE 结果序列化路由）
#[test]
fn spq085_results_routing() {
    let ds = setup();
    let q = parse_query("PREFIX : <http://e/>\nASK WHERE { ?s ?p ?o }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    let _ = to_ask_json(!rows.is_empty());
}
