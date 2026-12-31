//! SHACL 1.2 自定义表达式函数（批 R T6-A3，ADR-R10）：sh:ListParameterExpressionFunction
//! 三体形态落地锁——
//! - SHC-155：shnex 体（instanceCount 镜像：`shnex:count [ shnex:instancesOf
//!   [ shnex:arg 0 ] ]`，实参经 shnex:arg 0 引用，子类闭包计数 2）；
//! - SHC-156：sh:select 体（langLabelCount 镜像：$argN 预绑 + optional
//!   defaultValue + 四调用形态〔显式/缺省默认/替换/未绑实参 → 未绑〕）；
//! - SHC-157：sh:sparqlExpr 体（spacedConcat 镜像：表达式文本合成 SELECT +
//!   $arg0/$arg1 代入）。
//!
//! 机制锚：rena-sparql CustomFnResolver 钩（SPQ-180）+ lint⑤ 收窄（SHC-071
//! 翻转——?value 非预绑时 BIND 合法）+ 递归深度护栏 MAX_FN_DEPTH=32。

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
@prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .
";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("http://ex.org/{local}")))
}

/// 桥装配校验（sparql_forms12.rs 同例）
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

// 覆盖:测试设计§2.3 SHC-155（shnex 体——instanceCount-example 镜像：
// count(instancesOf(arg0))，Name 类含 FemaleName 子类实例共 2 → value 2^^integer）
#[test]
fn shc155_shnex_body_instance_count() {
    let shapes = format!(
        "{PRE}:instanceCount
  a sh:ListParameterExpressionFunction ;
  sh:bodyExpression [
    shnex:count [
      shnex:instancesOf [
        shnex:arg 0
      ]
    ]
  ] ;
  sh:parameter [ a sh:Parameter ; sh:path shnex:arg0 ; sh:nodeKind sh:IRI ] .
:S a sh:NodeShape ;
  sh:targetNode :TestResource ;
  sh:sparql :S-sparql .
:S-sparql
  sh:severity sh:Warning ;
  sh:select \"PREFIX ex: <http://ex.org/> SELECT $this ?value WHERE {{ BIND (ex:instanceCount(ex:Name) AS ?value) }}\" .
"
    );
    let data = format!(
        "{PRE}:Ashley a :Name .
:Betty a :FemaleName .
:FemaleName rdfs:subClassOf :Name .
"
    );
    let r = validate_with_bridge(&shapes, &data);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let v = &r.results[0];
    assert_eq!(v.severity, sh("Warning"), "{v:?}");
    let Some(Term::Literal(l)) = &v.value else {
        panic!("value 应为字面量: {v:?}")
    };
    assert_eq!(l.lexical, "2", "{v:?}");
    assert_eq!(
        l.datatype.as_ref().map(|d| d.0.as_str()),
        Some("http://www.w3.org/2001/XMLSchema#integer"),
        "{v:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-156（sh:select 体——langLabelCount-example 镜像：
// 四调用形态 ?v1=2（显式 en）/?v2=2（缺省吃 defaultValue en）/?v3=1（de）/
// ?v4 未绑（arg0 未绑 → 调用无值，bound(?v4)=false）→ \"2 2 1 false\"）
#[test]
fn shc156_select_body_lang_label_count() {
    let shapes = format!(
        "{PRE}:langLabelCount
  a sh:ListParameterExpressionFunction ;
  sh:bodyExpression [
    sh:select \"PREFIX ex: <http://ex.org/> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(?label) AS ?result) WHERE {{ ?predicate rdfs:subPropertyOf* rdfs:label . $arg0 ?predicate ?label . BIND (COALESCE($arg1, 'en') AS ?matchLang) . FILTER langMatches(lang(?label), ?matchLang) }}\" ;
  ] ;
  sh:parameter [ a sh:Parameter ; sh:path shnex:arg0 ; sh:nodeKind sh:IRI ] ;
  sh:parameter [ a sh:Parameter ; sh:path shnex:arg1 ; sh:datatype xsd:string ; sh:defaultValue \"en\" ; sh:optional true ] .
:S a sh:NodeShape ;
  sh:targetNode :TestResource ;
  sh:sparql :S-sparql .
:S-sparql
  sh:severity sh:Warning ;
  sh:select \"PREFIX ex: <http://ex.org/> SELECT $this ?value WHERE {{ BIND (ex:langLabelCount(ex:Cougar, 'en') AS ?v1) . BIND (ex:langLabelCount(ex:Cougar) AS ?v2) . BIND (ex:langLabelCount(ex:Cougar, 'de') AS ?v3) . BIND (ex:langLabelCount(?none, 'en') AS ?v4) . BIND (CONCAT(str(?v1), ' ', str(?v2), ' ', str(?v3), ' ', str(bound(?v4))) AS ?value) }}\" .
"
    );
    let data = format!(
        "{PRE}:Cougar rdfs:label \"Cougar\"@en ; rdfs:label \"Mountain Lion\"@en-US ; rdfs:label \"Puma\"@de .\n"
    );
    let r = validate_with_bridge(&shapes, &data);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let Some(Term::Literal(l)) = &r.results[0].value else {
        panic!("value 应为字面量: {:?}", r.results[0])
    };
    assert_eq!(l.lexical, "2 2 1 false", "{:?}", r.results[0]);
}

// 覆盖:测试设计§2.3 SHC-157（sh:sparqlExpr 体——spacedConcat-example 镜像：
// CONCAT($arg0, ' ', $arg1) 合成 SELECT 求值 → \"John Doe\"）
#[test]
fn shc157_sparql_expr_body_spaced_concat() {
    let shapes = format!(
        "{PRE}:spacedConcat
  a sh:ListParameterExpressionFunction ;
  sh:bodyExpression [
    sh:sparqlExpr \"CONCAT($arg0, ' ', $arg1)\"
  ] ;
  sh:parameter [ a sh:Parameter ; sh:path shnex:arg0 ; sh:datatype xsd:string ] ;
  sh:parameter [ a sh:Parameter ; sh:path shnex:arg1 ; sh:datatype xsd:string ] .
:S a sh:NodeShape ;
  sh:targetNode :TestResource ;
  sh:sparql :S-sparql .
:S-sparql
  sh:severity sh:Warning ;
  sh:select \"PREFIX ex: <http://ex.org/> SELECT $this ?value WHERE {{ BIND (ex:spacedConcat('John', 'Doe') AS ?value) }}\" .
"
    );
    let r = validate_with_bridge(&shapes, "");
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let Some(Term::Literal(l)) = &r.results[0].value else {
        panic!("value 应为字面量: {:?}", r.results[0])
    };
    assert_eq!(l.lexical, "John Doe", "{:?}", r.results[0]);
    let _ = nn; // nn 备用（断言面暂全字面量）
}
