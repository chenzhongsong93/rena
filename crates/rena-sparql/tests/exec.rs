//! BGP 执行器 + sparql-results+json 序列化测试
//!（测试设计 §2.2 SPQ-031/061；§2.6 FSK 响应格式；接口文档 §1.1）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::exec::execute_select;
use rena_sparql::parse_select;
use rena_sparql::results::to_json;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn insert(ds: &MemoryDataset, s: &str, p: &str, o: Term) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new(s)),
        NamedNode::new(p),
        o,
    ))
    .unwrap();
    tx.commit().unwrap();
}

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,

        dir: None,
    })
}

/// Term 的字符串视图（断言辅助：NamedNode→IRI，Literal→lexical，BlankNode→标签）
/// 批 D T3：Bindings 升级为 HashMap<String, Term>，断言经此取词法值
fn term_val(t: &Term) -> &str {
    match t {
        Term::NamedNode(n) => &n.0,
        Term::Literal(l) => &l.lexical,
        Term::BlankNode(b) => b,
        Term::Triple(_) => "<<triple term>>",
    }
}

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// 计划原始冒烟数据：单 Character 裴澈
fn setup() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://ex/peiche", RDF_TYPE, nn("http://ex/Character"));
    insert(&ds, "http://ex/peiche", "http://ex/name", lit("裴澈"));
    ds
}

/// 多实体数据：两个 Character + 一个 Book（验证 join 过滤不串行）
fn setup_multi() -> MemoryDataset {
    let ds = setup();
    insert(
        &ds,
        "http://ex/lianhua",
        RDF_TYPE,
        nn("http://ex/Character"),
    );
    insert(&ds, "http://ex/lianhua", "http://ex/name", lit("莲华"));
    insert(&ds, "http://ex/rena-book", RDF_TYPE, nn("http://ex/Book"));
    insert(&ds, "http://ex/rena-book", "http://ex/name", lit("rena书"));
    ds
}

// 覆盖:测试设计§2.2 SPQ-061（两模式 join 正确性，计划原有用例）
#[test]
fn bgp_two_pattern_join() {
    let ds = setup();
    let q = parse_select(
        "PREFIX : <http://ex/>\nSELECT ?s ?name WHERE { ?s a :Character . ?s :name ?name }",
    )
    .unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("name").map(term_val), Some("裴澈"));
    assert_eq!(rows[0].get("s").map(term_val), Some("http://ex/peiche"));
}

// 覆盖:测试设计§2.2 SPQ-061（join 真正用已绑定值过滤：Book 的 name 不得混入）
#[test]
fn bgp_join_filters_by_bound_subject() {
    let ds = setup_multi();
    let q = parse_select(
        "PREFIX : <http://ex/>\nSELECT ?s ?name WHERE { ?s a :Character . ?s :name ?name }",
    )
    .unwrap();
    let mut rows = execute_select(&ds, &q).unwrap();
    rows.sort_by_key(|r| r.get("name").unwrap().clone());
    assert_eq!(rows.len(), 2, "Book 的 name 不应进入 join 结果: {rows:?}");
    let pairs: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (term_val(&r["s"]), term_val(&r["name"])))
        .collect();
    assert_eq!(
        pairs,
        vec![("http://ex/lianhua", "莲华"), ("http://ex/peiche", "裴澈"),]
    );
}

// 覆盖:测试设计§2.2 SPQ-061（同一变量在模式内重复出现：自环匹配）
#[test]
fn bgp_repeated_var_in_pattern_self_loop() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://ex/a", "http://ex/knows", nn("http://ex/a")); // 自环
    insert(&ds, "http://ex/a", "http://ex/knows", nn("http://ex/b"));
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s :knows ?s }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("s").map(term_val), Some("http://ex/a"));
}

// 覆盖:测试设计§2.2 SPQ-061（常量客体过滤：字面量精确匹配）
#[test]
fn bgp_constant_literal_object() {
    let ds = setup_multi();
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s :name \"莲华\" }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("s").map(term_val), Some("http://ex/lianhua"));
}

// ============================================================================
// #债36（P1-I T3 补丁轮）：RDF 1.1 §3.3 plain literal ≡ xsd:string——库存
// canonical simple literal（datatype None）与查询侧 `"foo"^^xsd:string`
// pattern/FILTER 经归一后 derived 判等（修复前 Some ≠ None 双侧发散，
// 查询差分 q02/q14-q17/u03 豁免根因）。
// ============================================================================

// 覆盖:#债36 BGP 常量客体——typed pattern 命中 canonical 库存（q02 FILTER 场景的 BGP 形态）
#[test]
fn bgp_typed_string_pattern_matches_canonical_store() {
    let ds = MemoryDataset::new(1);
    insert(&ds, "http://ex/pei", "http://ex/characterId", lit("pei"));
    let q = parse_select(
        "PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s :characterId \"pei\"^^<http://www.w3.org/2001/XMLSchema#string> }",
    )
    .unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    assert_eq!(
        rows.len(),
        1,
        "typed pattern 应命中 canonical 库存（#债36）"
    );
    assert_eq!(rows[0].get("s").map(term_val), Some("http://ex/pei"));
}

// 覆盖:测试设计§2.2 SPQ-061 边界（空结果：无匹配不 panic、不造假行）
#[test]
fn bgp_empty_result() {
    let ds = setup();
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s a :Dragon }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    assert!(rows.is_empty());
}

// 覆盖:测试设计§2.6 FSK 响应格式（head.vars + results.bindings 结构）
#[test]
fn results_json_shape() {
    let ds = setup();
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s a :Character }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    let json = to_json(&q, &rows);
    assert_eq!(json["head"]["vars"][0], "s");
    assert_eq!(
        json["results"]["bindings"][0]["s"]["value"],
        "http://ex/peiche"
    );
}

// 覆盖:接口文档§1.1（uri type vs literal type 正确区分）
#[test]
fn results_json_distinguishes_uri_and_literal() {
    let ds = setup();
    let q = parse_select(
        "PREFIX : <http://ex/>\nSELECT ?s ?name WHERE { ?s a :Character . ?s :name ?name }",
    )
    .unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    let json = to_json(&q, &rows);
    let b = &json["results"]["bindings"][0];
    assert_eq!(b["s"]["type"], "uri");
    assert_eq!(b["s"]["value"], "http://ex/peiche");
    assert_eq!(b["name"]["type"], "literal");
    assert_eq!(b["name"]["value"], "裴澈");
}

// 覆盖:测试设计§2.2 SPQ-031（变量作用域/投影：输出只含投影变量）
#[test]
fn results_json_projection_scoping() {
    let ds = setup();
    let q = parse_select(
        "PREFIX : <http://ex/>\nSELECT ?name WHERE { ?s a :Character . ?s :name ?name }",
    )
    .unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    // 执行器行内可有 ?s（join 中间变量），但序列化输出只投影 ?name
    let json = to_json(&q, &rows);
    assert_eq!(json["head"]["vars"].as_array().unwrap(), &["name"]);
    let b = json["results"]["bindings"][0].as_object().unwrap();
    assert!(b.contains_key("name"));
    assert!(!b.contains_key("s"), "非投影变量不得出现在输出: {b:?}");
}

// 覆盖:测试设计§2.6 FSK 响应格式（空结果集仍是合法 sparql-results+json）
#[test]
fn results_json_empty_bindings() {
    let ds = setup();
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s a :Dragon }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    let json = to_json(&q, &rows);
    assert_eq!(json["head"]["vars"].as_array().unwrap(), &["s"]);
    assert_eq!(json["results"]["bindings"].as_array().unwrap().len(), 0);
}
