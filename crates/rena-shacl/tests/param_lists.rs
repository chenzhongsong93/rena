//! 约束参数列表多值形态（批 R T6，ADR-R8）：SHACL 1.2 把七个约束参数从单值
//! 推广为「IRI 或 RDF 列表」——
//! - sh:class / sh:datatype / sh:nodeKind 列表 = **并集**（值须命中任一成员；
//!   datatype-003/nodeKind-002/class-002(property) 实证）；
//! - sh:equals / sh:disjoint / sh:lessThan / sh:lessThanOrEquals 列表 =
//!   **sequence path**（对 focus 求路径值集再比对；equals-002/disjoint-002/
//!   lessThan-003 实证）；
//! - 列表成员非 IRI → MalformedShape fail-closed（不收静默截断）。
//!
//! 单 IRI 旧形态 = Predicate/单员并集，1.1 门禁零退化铁线。

mod common;

use common::{parse_quads, validate_str};
use rena_rdf::term::{NamedNode, Term};
use rena_shacl::constraint::Constraint;
use rena_shacl::shape::{sh, ShapesGraph};

const PRE: &str = "@prefix : <http://ex.org/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("http://ex.org/{local}")))
}

// 覆盖:测试设计§2.3 SHC-142（sh:datatype 列表并集——datatype-003 镜像：rdf:HTML
// 违例 / langString·xsd:string 合规）
#[test]
fn shc142_datatype_list_union() {
    let doc = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:datatype ( xsd:string rdf:langString ) ;
  sh:targetNode \"<span>Hello</span>\"^^rdf:HTML ;
  sh:targetNode \"G'day\"@en-AU ;
  sh:targetNode \"Hello\" .
"
    );
    let r = validate_str(&doc, &doc);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("DatatypeConstraintComponent")
    );
    assert!(!r.conforms);
}

// 覆盖:测试设计§2.3 SHC-143（sh:nodeKind 列表并集——nodeKind-002 镜像：IRI/bnode
// 合规，字面量违例）
#[test]
fn shc143_node_kind_list_union() {
    let doc = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:nodeKind ( sh:BlankNode sh:IRI ) ;
  sh:targetNode :John ;
  sh:targetNode _:bob ;
  sh:targetNode true .
"
    );
    let r = validate_str(&doc, &doc);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let v = &r.results[0];
    assert_eq!(
        v.source_constraint_component,
        sh("NodeKindConstraintComponent")
    );
    assert!(
        matches!(&v.value, Some(Term::Literal(l)) if l.lexical == "true"),
        "{v:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-144（sh:class 列表并集——property/class-002 镜像：
// SuperClass/OtherClass 实例（含 subClassOf 传递）合规，表外类型与字面量违例）
#[test]
fn shc144_class_list_union() {
    let doc = format!(
        "{PRE}:SuperClass a rdfs:Class .
:OtherClass a rdfs:Class .
:SubClass a rdfs:Class ; rdfs:subClassOf :SuperClass .
:SuperClassInstance a :SuperClass .
:SubClassInstance a :SubClass .
:OtherClassInstance a :OtherClass .
:S a sh:NodeShape ;
  sh:targetNode :Good ;
  sh:targetNode :Bad ;
  sh:property :S-p .
:S-p sh:path :p ; sh:class ( :SuperClass :OtherClass ) .
:Good :p :SuperClassInstance , :SubClassInstance , :OtherClassInstance .
:Bad :p :BadInstance , \"lit\" .
:BadInstance a :Unrelated .
:Unrelated a rdfs:Class .
"
    );
    let r = validate_str(&doc, &doc);
    assert_eq!(r.results.len(), 2, "{:?}", r.results);
    assert!(r
        .results
        .iter()
        .all(|v| v.source_constraint_component == sh("ClassConstraintComponent")));
    assert!(r.results.iter().all(|v| v.focus_node == nn("Bad")));
}

// 覆盖:测试设计§2.3 SHC-145（sh:equals sequence path——equals-002 镜像：列表 =
// ( ex:property2 ex:property3 ) 路径值集与 path 值集双向差集比对）
#[test]
fn shc145_equals_sequence_path() {
    let doc = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:targetNode :I1 ; sh:targetNode :I2 ; sh:targetNode :I3 ; sh:targetNode :I4 ;
  sh:targetNode :V1 ; sh:targetNode :V2 ;
  sh:property :S-p1 .
:S-p1 sh:path :property1 ; sh:equals ( :property2 :property3 ) .
:I1 :property1 \"A\" ; :property2 [ :property3 \"B\" ] .
:I2 :property1 \"A\" .
:I3 :property2 [ :property3 \"A\" ] .
:I4 :property1 \"A\" , \"B\" ; :property2 [ :property3 \"A\" ] .
:V1 :property1 \"A\" ; :property2 [ :property3 \"A\" ] .
:V2 :property1 \"A\" , \"B\" ; :property2 [ :property3 \"A\" ] , [ :property3 \"B\" ] .
"
    );
    let r = validate_str(&doc, &doc);
    // 违例：I1（path 多出 "A" / equals 侧多出 "B" 各一）、I2（path 多出 "A"）、
    // I3（equals 侧多出 "A"）、I4（path 多出 "B"）——每差集成员一条
    let comp = sh("EqualsConstraintComponent");
    let by_focus = |f: &str| {
        r.results
            .iter()
            .filter(|v| v.focus_node == nn(f) && v.source_constraint_component == comp)
            .count()
    };
    assert_eq!(by_focus("I1"), 2, "{:?}", r.results);
    assert_eq!(by_focus("I2"), 1, "{:?}", r.results);
    assert_eq!(by_focus("I3"), 1, "{:?}", r.results);
    assert_eq!(by_focus("I4"), 1, "{:?}", r.results);
    assert_eq!(by_focus("V1"), 0, "{:?}", r.results);
    assert_eq!(by_focus("V2"), 0, "{:?}", r.results);
}

// 覆盖:测试设计§2.3 SHC-146（sh:disjoint sequence path——disjoint-002 镜像：
// 形状自身 path 亦为 sequence；两侧路径值集相交即违例）
#[test]
fn shc146_disjoint_sequence_path() {
    let doc = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:targetNode :I1 ; sh:targetNode :I2 ; sh:targetNode :V1 ;
  sh:property :S-p .
:S-p sh:path ( :property1 :property2 ) ; sh:disjoint ( :property3 :property4 ) .
:I1 :property1 [ :property2 \"A\" ] ; :property3 [ :property4 \"A\" ] .
:I2 :property1 [ :property2 \"A\" ] , [ :property2 \"B\" ] ; :property3 [ :property4 \"B\" ] .
:V1 :property1 [ :property2 \"A\" ] ; :property3 [ :property4 \"B\" ] .
"
    );
    let r = validate_str(&doc, &doc);
    let comp = sh("DisjointConstraintComponent");
    let by_focus = |f: &str| {
        r.results
            .iter()
            .filter(|v| v.focus_node == nn(f) && v.source_constraint_component == comp)
            .count()
    };
    assert_eq!(by_focus("I1"), 1, "{:?}", r.results); // 交集 {"A"}
    assert_eq!(by_focus("I2"), 1, "{:?}", r.results); // 交集 {"B"}
    assert_eq!(by_focus("V1"), 0, "{:?}", r.results);
}

// 覆盖:测试设计§2.3 SHC-147（sh:lessThan sequence path——lessThan-003 镜像：
// path 值与 ( :property2 :property3 ) 路径值逐对比较，不可比/不小于即违例）
#[test]
fn shc147_less_than_sequence_path() {
    let doc = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:targetNode :I1 ; sh:targetNode :V1 ;
  sh:property :S-p .
:S-p sh:path :property1 ; sh:lessThan ( :property2 :property3 ) .
:I1 :property1 4 ; :property2 [ :property3 2 ] .
:V1 :property1 4 ; :property2 [ :property3 6 ] .
"
    );
    let r = validate_str(&doc, &doc);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].focus_node, nn("I1"));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("LessThanConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-148（列表成员非 IRI fail-closed——sh:class ( :A "str" )
// → MalformedShape，不静默截断）
#[test]
fn shc148_list_member_non_iri_fail_closed() {
    let doc = format!("{PRE}:S a sh:NodeShape ; sh:targetNode :x ; sh:class ( :A \"str\" ) .\n");
    let outcome = ShapesGraph::from_quads(&parse_quads(&doc));
    assert!(
        matches!(
            outcome,
            Err(rena_shacl::error::ShaclError::MalformedShape(_))
        ),
        "列表成员字面量须 MalformedShape: {outcome:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-149（单 IRI 旧形态零退化锚——1.1 class-001 同形态：
// 单值参数行为与 Vec 化前一致）
#[test]
fn shc149_single_iri_legacy_unchanged() {
    let doc = format!(
        "{PRE}:S a sh:NodeShape ; sh:class :C ; sh:targetNode :i , :bad .
:C a rdfs:Class .
:i a :C .
:bad a :Other .
:Other a rdfs:Class .
"
    );
    let r = validate_str(&doc, &doc);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].focus_node, nn("bad"));

    // 解析产物断言：单 IRI → 单员 Vec（零退化形态锚）
    let sg = ShapesGraph::from_quads(&parse_quads(&doc)).expect("shapes 解析");
    let s = sg.get(&nn("S")).expect("shape S");
    assert!(
        s.constraints
            .iter()
            .any(|c| matches!(c, Constraint::Class(v) if v.len() == 1)),
        "单 IRI → 单员 Vec: {:?}",
        s.constraints
    );
}
