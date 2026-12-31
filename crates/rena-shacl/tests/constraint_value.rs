//! value 约束族正反例（批 F T2；SHC-005~018 段）

mod common;

use common::validate_str;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_shacl::shape::sh;

const EX: &str = "http://ex.org/";
const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

fn shapes_with(constraint_line: &str) -> String {
    format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ; {constraint_line} .\n"
    )
}

// 覆盖:测试设计§2.3 SHC-005/006（sh:class 正/反；反例走 subClassOf 闭包）
#[test]
fn shc005_006_class_conforms_and_violation() {
    // 正：值类型经闭包命中
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n:A :p :v . :v a :Sub . :Sub rdfs:subClassOf :C .\n"),
        &shapes_with("sh:class :C"),
    );
    assert!(ok.conforms, "值 :v a :Sub, :Sub subClassOf :C 应合规");
    // 反：值无类型
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :v .\n"),
        &shapes_with("sh:class :C"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("ClassConstraintComponent")
    );
    assert_eq!(bad.results[0].value, Some(nn("v")));
    // 反：字面量值必违例
    let lit = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"x\" .\n"),
        &shapes_with("sh:class :C"),
    );
    assert!(!lit.conforms);
}

// 覆盖:测试设计§2.3 SHC-007/008（sh:datatype 正/反 + ill-typed 判违例，详设§3.3.10）
#[test]
fn shc007_008_datatype_and_ill_typed() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"abc\" .\n"),
        &shapes_with("sh:datatype xsd:string"),
    );
    assert!(ok.conforms, "简单字面量按 xsd:string 计");
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"abc\"@en .\n"),
        &shapes_with("sh:datatype xsd:string"),
    );
    assert!(
        !bad.conforms,
        "语言字面量按 rdf:langString 计，≠ xsd:string"
    );
    // ill-typed 判违例（datatype-ill-formed-data.ttl 实证三值："300"^^xsd:byte（值域溢出）/
    // "c"^^xsd:byte（词法非法）判 ill-typed、"55"^^xsd:integer 合法，详设 §3.3.10，I7）
    let ill_lex = validate_str(
        &format!("@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n:A :p \"c\"^^xsd:byte .\n"),
        &shapes_with("sh:datatype xsd:byte"),
    );
    assert!(
        !ill_lex.conforms,
        "词法非法判 ill-typed → datatype 约束违例"
    );
    let ill_range = validate_str(
        &format!("@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n:A :p \"300\"^^xsd:byte .\n"),
        &shapes_with("sh:datatype xsd:byte"),
    );
    assert!(
        !ill_range.conforms,
        "派生整数类型值域溢出（300 > i8::MAX）判 ill-typed → datatype 约束违例（I7）"
    );
    let well = validate_str(
        &format!("@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n:A :p \"55\"^^xsd:integer .\n"),
        &shapes_with("sh:datatype xsd:integer"),
    );
    assert!(well.conforms, "datatype-ill-formed-data.ttl 第三值：合法");
}

// 覆盖:测试设计§2.3 SHC-009/010（sh:nodeKind 正/反）
#[test]
fn shc009_010_node_kind() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :v .\n"),
        &shapes_with("sh:nodeKind sh:IRI"),
    );
    assert!(ok.conforms);
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"x\" .\n"),
        &shapes_with("sh:nodeKind sh:IRI"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("NodeKindConstraintComponent")
    );
    let bnode_ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p [ :q 1 ] .\n"),
        &shapes_with("sh:nodeKind sh:BlankNodeOrLiteral"),
    );
    assert!(bnode_ok.conforms);
}

// 覆盖:测试设计§2.3 SHC-011/012（sh:hasValue 正/反）
#[test]
fn shc011_012_has_value() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :v .\n"),
        &shapes_with("sh:hasValue :v"),
    );
    assert!(ok.conforms);
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :w .\n"),
        &shapes_with("sh:hasValue :v"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("HasValueConstraintComponent")
    );
    assert_eq!(bad.results[0].value, Some(nn("v")));
}

// 覆盖:测试设计§2.3 SHC-013/014（sh:in 正/反）
#[test]
fn shc013_014_in() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :v .\n"),
        &shapes_with("sh:in ( :v :w )"),
    );
    assert!(ok.conforms);
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :x .\n"),
        &shapes_with("sh:in ( :v :w )"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("InConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-015（sh:equals：path 值集 = 兄弟属性值集；
// I3：双向差集逐成员各产一条违例，equals-001 实证）
#[test]
fn shc015_equals() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 . :A :q 1 .\n"),
        &shapes_with("sh:equals :q"),
    );
    assert!(ok.conforms);
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 . :A :q 2 .\n"),
        &shapes_with("sh:equals :q"),
    );
    assert!(!bad.conforms);
    // equals-001 实证：双向差集逐成员各一条（:p 的 1 缺于 :q、:q 的 2 缺于 :p）
    assert_eq!(bad.results.len(), 2);
    assert!(bad
        .results
        .iter()
        .all(|r| r.source_constraint_component == sh("EqualsConstraintComponent")));
}

// 覆盖:测试设计§2.3 SHC-016（sh:disjoint：两属性值集交集须为空）
#[test]
fn shc016_disjoint() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 . :A :q 2 .\n"),
        &shapes_with("sh:disjoint :q"),
    );
    assert!(ok.conforms);
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 . :A :q 1 .\n"),
        &shapes_with("sh:disjoint :q"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("DisjointConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-017（sh:lessThan 逐对比较，lessThan-001 语义库级锁）
#[test]
fn shc017_less_than() {
    // (4,4) → 违例 value 4；({4,6},5) → 仅 (6,5) 违例 value 6；无 :q → 零违例
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 4 . :A :q 4 .\n"),
        &shapes_with("sh:lessThan :q"),
    );
    assert!(!bad.conforms);
    let r2 = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 4 , 6 . :A :q 5 .\n"),
        &shapes_with("sh:lessThan :q"),
    );
    assert_eq!(r2.results.len(), 1, "仅 (6,5) 一对违例");
    assert_eq!(
        r2.results[0].value,
        Some(Term::Literal(Literal {
            lexical: "6".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
            lang: None,

            dir: None,
        }))
    );
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 3.1 , 3.2 .\n"),
        &shapes_with("sh:lessThan :q"),
    );
    assert!(
        ok.conforms,
        "无兄弟属性值 → 零违例（lessThan-001 ValidResource2 实证）"
    );
}

// 覆盖:测试设计§2.3 SHC-018（sh:lessThanOrEquals）
#[test]
fn shc018_less_than_or_equals() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 4 . :A :q 4 .\n"),
        &shapes_with("sh:lessThanOrEquals :q"),
    );
    assert!(ok.conforms, "相等满足 lessThanOrEquals");
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 5 . :A :q 4 .\n"),
        &shapes_with("sh:lessThanOrEquals :q"),
    );
    assert!(!bad.conforms);
}
