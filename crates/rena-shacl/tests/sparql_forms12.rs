//! SHACL 1.2 SPARQL 面新形态（批 R T6，ADR-R9）：五条豁免实测裁决落地——
//! - SHC-150：sh:sparql 约束节点级 sh:severity 覆写（sparql/node#sparql-001）；
//! - SHC-151：图级前缀收集——`a sh:ShapesGraph` 节点的 sh:declare 并入全部
//!   SPARQL 查询前缀头（sparql/node#prefixes-002；非 ShapesGraph 节点的 declare
//!   不收集 + 查询文本本地 PREFIX 覆写优先）；
//! - SHC-152：validator sh:message `{?param}` 占位替换（sparql/component#
//!   propertyValidator-select-001；1.1 同名条目期望面无 message 字段——子集
//!   比对零退化）；
//! - SHC-153：sh:values SPARQL 计算值节点（sparql/property#property-select-001——
//!   属性形状值节点 = path 枚举 ∪ SELECT 产出）；
//! - SHC-154：sh:targetNode [ sh:select ] SPARQL target（sparql/targets#
//!   targetNode-select-001）。
//!
//! 装配面：无 SparqlEvaluator 注入 → WARN 跳过（ADR-N4 同例）；求值错误 →
//! cx.failure fail-closed（ADR-N3 同例）。

mod common;

use common::{parse_quads, ShaclSparqlBridge};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::report::ValidationReport;
use rena_shacl::shape::{sh, ShapesGraph};
use rena_shacl::sparql_eval::SHAPES_GRAPH_IRI;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const PRE: &str = "@prefix : <http://ex.org/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("http://ex.org/{local}")))
}

/// 桥装配校验（sparql_bridge.rs 同例）：shapes 三元组物化为 $shapesGraph 命名图
/// + 数据图入默认图 + ShaclSparqlBridge 注入
fn validate_with_bridge(shapes: &str, data: &str) -> ValidationReport {
    let sg = ShapesGraph::from_quads(&parse_quads(shapes)).expect("shapes 解析");
    let shape_quads = parse_quads(shapes);
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in parse_quads(data) {
            tx.insert(&q).expect("insert data");
        }
        for q in &shape_quads {
            tx.insert(&Quad {
                g: Some(NamedNode::new(SHAPES_GRAPH_IRI)),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            })
            .expect("insert shapes");
        }
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("default_graph");
    CoreValidator::with_sparql_evaluator(std::sync::Arc::new(ShaclSparqlBridge))
        .validate(&g, &sg)
        .expect("validate")
}

// 覆盖:测试设计§2.3 SHC-150（sh:sparql 约束节点级 sh:severity 覆写——
// sparql/node#sparql-001 镜像：Warning 透传 + message 直通 + conforms=false
// 〔Warning ∈ 默认不允许集，ADR-R7〕）
#[test]
fn shc150_sparql_constraint_severity_override() {
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:targetNode :bad ;
  sh:sparql :S-sparql .
:S-sparql
  sh:message \"Cannot have a label\" ;
  sh:severity sh:Warning ;
  sh:select \"PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT $this ?path ?value WHERE {{ $this ?path ?value . FILTER (?path = rdfs:label) }}\" .
"
    );
    let data = format!("{PRE}:bad rdfs:label \"Invalid resource 1\" .\n");
    let r = validate_with_bridge(&shapes, &data);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let v = &r.results[0];
    assert_eq!(v.severity, sh("Warning"), "{v:?}");
    assert_eq!(v.focus_node, nn("bad"));
    assert_eq!(
        v.source_constraint_component,
        sh("SPARQLConstraintComponent")
    );
    assert_eq!(v.source_constraint, Some(nn("S-sparql")));
    assert!(
        v.messages
            .iter()
            .any(|m| m.lexical == "Cannot have a label"),
        "{v:?}"
    );
    assert!(!r.conforms, "Warning ∈ 默认不允许集 → conforms=false");
}

// 覆盖:测试设计§2.3 SHC-151（图级 sh:ShapesGraph sh:declare 前缀收集——
// sparql/node#prefixes-002 镜像：test: 前缀经图级声明可达 → 违例；本地 PREFIX
// 重定义 → 无违例；非 ShapesGraph 节点的 declare 不收集）
#[test]
fn shc151_graph_level_shapes_graph_declare() {
    let shapes = format!(
        "{PRE}:PrefixDeclaration
  a sh:PrefixDeclaration ;
  sh:namespace \"http://example.com/ns#\" ;
  sh:prefix \"ex\" .
:UnusedPrefixDeclaration
  a sh:PrefixDeclaration ;
  sh:namespace \"http://example.com/ns2#\" ;
  sh:prefix \"ex\" .
:SomeNonOntology
  a rdfs:Resource ;
  sh:declare :UnusedPrefixDeclaration .
:SomeShapesGraph
  a sh:ShapesGraph ;
  sh:declare [
    sh:namespace \"http://test.com/ns#\"^^xsd:anyURI ;
    sh:prefix \"test\" ;
  ] ;
  sh:declare :PrefixDeclaration .
:Q1 sh:select \"SELECT $this ?value WHERE {{ $this ex:property ?value . FILTER (?value = test:Value) }}\" .
:Q2 sh:select \"PREFIX test: <urn:other:ns> SELECT $this ?value WHERE {{ $this ex:property ?value . FILTER (?value = test:Value) }}\" .
:S a sh:NodeShape ;
  sh:sparql :Q1 ;
  sh:sparql :Q2 ;
  sh:targetNode :bad .
"
    );
    // 图级 ex → http://example.com/ns#（:PrefixDeclaration 声明），与 Q1 的
    // ex:property 展开对齐（W3C prefixes-002 镜像：ex:property 经图级声明解析）
    let data = format!("{PRE}:bad <http://example.com/ns#property> <http://test.com/ns#Value> .\n");
    let r = validate_with_bridge(&shapes, &data);
    // Q1 命中（图级 test: → test.com/ns#）一条违例；Q2 本地重定义 urn:other:ns 不命中
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].source_constraint, Some(nn("Q1")));
}

// 覆盖:测试设计§2.3 SHC-152（validator sh:message {?param} 占位替换——
// propertyValidator-select-001 镜像：两条属性形状各带 ex:lang 参数，违例
// message 分别替换为 en/de）
#[test]
fn shc152_validator_message_param_substitution() {
    let shapes = format!(
        "{PRE}:LanguageConstraintComponentUsingSELECT
  a sh:ConstraintComponent ;
  sh:parameter [
      sh:path :lang ;
      sh:datatype xsd:string ;
  ] ;
  sh:propertyValidator [
      a sh:SPARQLSelectValidator ;
      sh:message \"Values are literals with language \\\"{{?lang}}\\\"\" ;
      sh:select \"SELECT DISTINCT $this ?value WHERE {{ $this $PATH ?value . FILTER (!isLiteral(?value) || !langMatches(lang(?value), $lang)) }}\" ;
  ] .
:S a sh:NodeShape ;
  sh:targetClass :Country ;
  sh:property [ sh:path :englishLabel ; :lang \"en\" ] ;
  sh:property [ sh:path :germanLabel ; :lang \"de\" ] .
:Country a rdfs:Class .
"
    );
    let data =
        format!("{PRE}:bad a :Country ; :englishLabel \"Munich\" ; :germanLabel \"Muenchen\" .\n");
    let r = validate_with_bridge(&shapes, &data);
    assert_eq!(r.results.len(), 2, "{:?}", r.results);
    let msgs: Vec<&str> = r
        .results
        .iter()
        .flat_map(|v| v.messages.iter().map(|m| m.lexical.as_str()))
        .collect();
    assert!(
        msgs.contains(&"Values are literals with language \"en\""),
        "{msgs:?}"
    );
    assert!(
        msgs.contains(&"Values are literals with language \"de\""),
        "{msgs:?}"
    );
    assert!(
        r.results.iter().all(|v| v.source_constraint_component.0
            == "http://ex.org/LanguageConstraintComponentUsingSELECT"),
        "{:?}",
        r.results
    );
}

// 覆盖:测试设计§2.3 SHC-153（sh:values SPARQL 计算值节点——property-select-001
// 镜像：path 无数据值，计算值 \"John Muir\" 满足 hasValue + datatype → conforms）
#[test]
fn shc153_values_computed_value_nodes() {
    let shapes = format!(
        "{PRE}:Person-fullName
  a sh:PropertyShape ;
  sh:path :fullName ;
  sh:values [
    sh:select \"PREFIX ex: <http://ex.org/> SELECT ?fullName WHERE {{ $this ex:firstName ?firstName . $this ex:lastName ?lastName . BIND (CONCAT(?firstName, ' ', ?lastName) AS ?fullName) }}\" ;
  ] ;
  sh:datatype xsd:string ;
  sh:hasValue \"John Muir\" .
:S a sh:NodeShape ;
  sh:targetClass :Person ;
  sh:property :Person-fullName .
:Person a rdfs:Class .
"
    );
    let data = format!("{PRE}:JohnMuir a :Person ; :firstName \"John\" ; :lastName \"Muir\" .\n");
    let r = validate_with_bridge(&shapes, &data);
    assert!(
        r.conforms && r.results.is_empty(),
        "计算值 John Muir 满足 hasValue+datatype: {r:?}"
    );

    // 反案：computed fullName ≠ 期望 → hasValue 违例（计算值确实进了值节点集）
    let data2 = format!("{PRE}:JohnMuir a :Person ; :firstName \"John\" ; :lastName \"Wayne\" .\n");
    let r2 = validate_with_bridge(&shapes, &data2);
    assert!(
        r2.results
            .iter()
            .any(|v| v.source_constraint_component == sh("HasValueConstraintComponent")),
        "{:?}",
        r2.results
    );
}

// 覆盖:测试设计§2.3 SHC-154（sh:targetNode [ sh:select ] SPARQL target——
// targetNode-select-001 镜像：SELECT 产出行首变量绑定 = target 节点；
// Benjamin 17 岁有驾照 → maxCount 0 违例；Klaus 48 不进 target）
#[test]
fn shc154_target_node_select() {
    let shapes = format!(
        "{PRE}:ChildShape
  a sh:NodeShape ;
  sh:targetNode [
    sh:select \"PREFIX ex: <http://ex.org/> SELECT ?person WHERE {{ ?person a ex:Person . ?person ex:age ?age . FILTER (?age < 18) }}\" ;
  ] ;
  sh:property :ChildShape-driversLicense .
:ChildShape-driversLicense
  a sh:PropertyShape ;
  sh:path :driversLicense ;
  sh:maxCount 0 .
"
    );
    let data = format!(
        "{PRE}:Benjamin a :Person ; :driversLicense \"123\" ; :age 17 .
:Klaus a :Person ; :driversLicense \"456\" ; :age 48 .
"
    );
    let r = validate_with_bridge(&shapes, &data);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].focus_node, nn("Benjamin"));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("MaxCountConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-162（批 R T6-C1，批 N ④注记清偿：NamedGraphView
// quads_in_graph 穿透——/shacl graph 参数形态下 SPARQL 约束 GRAPH $shapesGraph
// 不再恒空；shapes 命名图声明的类型断言命中 → 违例）
#[test]
fn shc162_named_graph_view_quads_in_graph_passthrough() {
    use rena_shacl::engine::NamedGraphView;
    // shapes 图含数据断言（:data 图内 :x a :Bad 经 shapes 图内 SPA 约束引用）
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:targetNode :x ;
  sh:sparql :S-sparql .
:S-sparql sh:select \"PREFIX ex: <http://ex.org/> SELECT $this ?value WHERE {{ GRAPH $shapesGraph {{ ex:marker ex:flags ?value }} }}\" .
:marker :flags :hit .
"
    );
    // 数据图入命名图 :data（默认图空——视图投影面）
    let data_g = NamedNode::new("http://ex.org/data");
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in parse_quads(&format!("{PRE}:x :p 1 .\n")) {
            tx.insert(&Quad {
                g: Some(data_g.clone()),
                s: q.s,
                p: q.p,
                o: q.o,
            })
            .expect("insert named data");
        }
        for q in &parse_quads(&shapes) {
            tx.insert(&Quad {
                g: Some(NamedNode::new(SHAPES_GRAPH_IRI)),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            })
            .expect("insert shapes");
        }
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("default_graph");
    let sg = ShapesGraph::from_quads(&parse_quads(&shapes)).expect("shapes 解析");
    let view = NamedGraphView::new(&g, data_g);
    // 穿透：约束内 GRAPH $shapesGraph 命中 :marker :flags :hit → 一违例；
    // 未覆写（trait 默认空迭代）→ 零违例
    let r = CoreValidator::with_sparql_evaluator(std::sync::Arc::new(ShaclSparqlBridge))
        .validate(&view, &sg)
        .expect("validate");
    assert_eq!(
        r.results.len(),
        1,
        "GRAPH $shapesGraph 穿透命中: {:?}",
        r.results
    );
    assert_eq!(r.results[0].value, Some(nn("hit")));
}
