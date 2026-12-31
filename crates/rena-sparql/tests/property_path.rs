//! Property Path v1（BFS）执行测试（批 D T6，ADR-D8）
//!
//! 覆盖：sequence（:p/:p）、inverse（^:p）、zero-or-one（:p?）、zero-or-more（:p*）、
//! one-or-more（:p+）、alternation（(:p|:q)）、BFS 防环（自环 :a :p :a 不死循环）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self};
use rena_sparql::exec::execute_algebra;
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn term(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

/// 链式夹具：:a :p :b . :b :p :c . :c :p :d
fn setup_path() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for (s, o) in [
        ("http://e/a", "http://e/b"),
        ("http://e/b", "http://e/c"),
        ("http://e/c", "http://e/d"),
    ] {
        tx.insert(&Quad {
            s: term(s),
            p: nn("http://e/p"),
            o: term(o),
            g: None,
        })
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

// 覆盖:测试设计§2.2 SPQ-071~080（Property Path v1 语义：sequence :p/:p）
#[test]
fn spq071_path_sequence() {
    let ds = setup_path();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?x ?z WHERE { ?x :p/:p ?z }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // :a→:c, :b→:d
    assert_eq!(rows.len(), 2);
}

// 覆盖:测试设计§2.2 SPQ-071~080（inverse ^:p）
#[test]
fn spq072_path_inverse() {
    let ds = setup_path();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?x ?y WHERE { ?x ^:p ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // 反向：:b→:a, :c→:b, :d→:c
    assert_eq!(rows.len(), 3);
}

// 覆盖:测试设计§2.2 SPQ-071~080（zero-or-one :p?）
#[test]
fn spq073_path_zero_or_one() {
    let ds = setup_path();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?x ?y WHERE { :a :p? ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // :a→:a（零跳）, :a→:b（一跳）
    assert_eq!(rows.len(), 2);
    // 绑定值断言（批 D T6 质量审查修复：不只数行数，验 ?y 绑定内容）
    let y_vals: std::collections::BTreeSet<_> = rows.iter().filter_map(|r| r.get("y")).collect();
    assert!(y_vals.contains(&term("http://e/a")), "零跳 :a→:a");
    assert!(y_vals.contains(&term("http://e/b")), "一跳 :a→:b");
}

// 覆盖:测试设计§2.2 SPQ-071~080（zero-or-more :p*）
#[test]
fn spq074_path_zero_or_more() {
    let ds = setup_path();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?y WHERE { :a :p* ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // :a→:a, :a→:b, :a→:c, :a→:d
    assert_eq!(rows.len(), 4);
    // 绑定值断言：?y 恰为 {:a, :b, :c, :d} 四个绑定
    let y_vals: std::collections::BTreeSet<_> = rows.iter().filter_map(|r| r.get("y")).collect();
    for expected in ["http://e/a", "http://e/b", "http://e/c", "http://e/d"] {
        assert!(
            y_vals.contains(&term(expected)),
            "zero-or-more 应绑定 {expected}"
        );
    }
}

// 覆盖:测试设计§2.2 SPQ-071~080（one-or-more :p+）
#[test]
fn spq075_path_one_or_more() {
    let ds = setup_path();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?y WHERE { :a :p+ ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // :a→:b, :a→:c, :a→:d
    assert_eq!(rows.len(), 3);
}

// 覆盖:测试设计§2.2 SPQ-071~080（alternation (:p|:q)）
#[test]
fn spq076_path_alternation() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        s: term("http://e/a"),
        p: nn("http://e/p"),
        o: term("http://e/x"),
        g: None,
    })
    .unwrap();
    tx.insert(&Quad {
        s: term("http://e/a"),
        p: nn("http://e/q"),
        o: term("http://e/y"),
        g: None,
    })
    .unwrap();
    tx.commit().unwrap();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?z WHERE { :a (:p|:q) ?z }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    assert_eq!(rows.len(), 2);
}

// 覆盖:测试设计§2.2 SPQ-071~080（BFS 防环：自环 :a :p :a 下 :p+ 不死循环）
#[test]
fn spq077_path_bfs_cycle_termination() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad {
        s: term("http://e/a"),
        p: nn("http://e/p"),
        o: term("http://e/a"),
        g: None,
    })
    .unwrap();
    tx.commit().unwrap();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?y WHERE { :a :p+ ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // 自环：仅 :a→:a，visited 集合防环不死循环
    assert_eq!(rows.len(), 1);
    // 绑定值断言：?y 恰绑定为 :a
    assert_eq!(
        rows[0].get("y"),
        Some(&term("http://e/a")),
        "自环下 ?y 仅绑定 :a"
    );
}

// 覆盖:测试设计§2.2 SPQ-071~080（菱形图去重：集合语义区别于多重集）
#[test]
fn spq078_path_diamond_dedup() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    // 菱形：:a :p :b, :a :p :c, :b :p :d, :c :p :d
    for (s, o) in [
        ("http://e/a", "http://e/b"),
        ("http://e/a", "http://e/c"),
        ("http://e/b", "http://e/d"),
        ("http://e/c", "http://e/d"),
    ] {
        tx.insert(&Quad {
            s: term(s),
            p: nn("http://e/p"),
            o: term(o),
            g: None,
        })
        .unwrap();
    }
    tx.commit().unwrap();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?y WHERE { :a :p+ ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // :a→:b, :a→:c, :a→:d（:d 经两条路径到达，集合语义只出现一次）
    let d_count = rows
        .iter()
        .filter(|r| r.get("y") == Some(&term("http://e/d")))
        .count();
    assert_eq!(d_count, 1, "菱形图 :d 只出现一次（集合语义，非多重集）");
}

// 覆盖:测试设计§2.2 SPQ-071~080（变量谓语回归：?x ?p ?y 走 IndexScan 不错路由 PathScan）
#[test]
fn spq079_variable_predicate_not_path() {
    let ds = setup_path();
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?x ?p ?y WHERE { ?x ?p ?y }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let rows = execute_algebra(&ds, &alg).unwrap();
    // 变量谓语 ?p 应绑定为 :p（走 IndexScan，不被 plan_pattern 错路由到 PathScan）
    assert!(!rows.is_empty(), "变量谓语查询有结果");
    assert!(
        rows.iter().all(|r| r.get("p") == Some(&term("http://e/p"))),
        "?p 绑定为 :p"
    );
}
