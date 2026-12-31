//! 验证报告结构与双形态序列化（批 F T4；SHC-049~054）

mod common;

use common::validate_str;
use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
use rena_rdf::term::{NamedNode, Term};
use rena_shacl::shape::{rdf_nn, sh, xsd_nn};

const EX: &str = "http://ex.org/";
const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

fn violating_report() -> rena_shacl::report::ValidationReport {
    validate_str(
        &format!("@prefix : <{EX}> .\n:A :q 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ;\n\
             \x20 sh:minCount 1 ; sh:message \"need p\"@en .\n"
        ),
    )
}

// 覆盖:测试设计§2.3 SHC-049（报告结构：ValidationResult 字段完整）
#[test]
fn shc049_report_structure_fields() {
    let r = violating_report();
    assert!(!r.conforms);
    assert!(!r.truncated);
    assert_eq!(r.results.len(), 1);
    let v = &r.results[0];
    assert_eq!(v.focus_node, nn("A"));
    assert_eq!(
        v.result_path,
        Some(rena_shacl::shape::property_shape::PathExpr::Predicate(
            NamedNode::new(format!("{EX}p"))
        ))
    );
    assert_eq!(v.value, None);
    assert_eq!(v.source_shape, nn("S"));
    assert_eq!(
        v.source_constraint_component,
        sh("MinCountConstraintComponent")
    );
    assert_eq!(v.severity, sh("Violation"), "默认 severity");
}

// 覆盖:测试设计§2.3 SHC-050（conforms=true 空报告）
#[test]
fn shc050_conforms_true_empty() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ; sh:minCount 1 .\n"
        ),
    );
    assert!(r.conforms);
    assert!(r.results.is_empty());
}

// 覆盖:测试设计§2.3 SHC-051（severity/message 传递进报告条目；
// C1：Warning 违例同样使 conforms=false，spec §3.6.1.1/severity-001 背书）
#[test]
fn shc051_severity_message_propagated() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :q 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ;\n\
             \x20 sh:minCount 1 ; sh:severity sh:Warning ; sh:message \"need p\"@en .\n"
        ),
    );
    assert!(
        !r.conforms,
        "任何 validation result 即不 conforms（不按 severity 过滤，spec §3.6.1.1，severity-001 背书）"
    );
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].severity, sh("Warning"), "severity 值传递保留");
    assert_eq!(r.results[0].messages.len(), 1);
    assert_eq!(r.results[0].messages[0].lexical, "need p");
    assert_eq!(r.results[0].messages[0].lang.as_deref(), Some("en"));
}

// 覆盖:测试设计§2.3 SHC-052（to_quads：sh:ValidationReport RDF 结构，套件 mf:result 同构）
#[test]
fn shc052_to_quads_validation_report_rdf() {
    let r = violating_report();
    let quads = r.to_quads();
    let has = |p: NamedNode, o: Term| quads.iter().any(|q| q.p == p && q.o == o);
    assert!(has(rdf_nn("type"), Term::NamedNode(sh("ValidationReport"))));
    assert!(has(
        sh("conforms"),
        Term::Literal(rena_rdf::term::Literal {
            lexical: "false".into(),
            datatype: Some(xsd_nn("boolean")),
            lang: None,

            dir: None,
        })
    ));
    assert!(has(rdf_nn("type"), Term::NamedNode(sh("ValidationResult"))));
    assert!(has(sh("focusNode"), nn("A")));
    assert!(has(
        sh("resultPath"),
        Term::NamedNode(NamedNode::new(format!("{EX}p")))
    ));
    assert!(has(
        sh("sourceConstraintComponent"),
        Term::NamedNode(sh("MinCountConstraintComponent"))
    ));
    assert!(has(sh("sourceShape"), nn("S")));
    assert!(has(sh("resultSeverity"), Term::NamedNode(sh("Violation"))));
    // message-001 语义：sh:resultMessage 保留
    assert!(quads.iter().any(|q| q.p == sh("resultMessage")
        && matches!(&q.o, Term::Literal(l) if l.lexical == "need p" && l.lang.as_deref() == Some("en"))));
}

// 覆盖:测试设计§2.3 SHC-053（to_turtle：Turtle 序列化可解析回读，roundtrip）
#[test]
fn shc053_to_turtle_roundtrip() {
    let r = violating_report();
    let ttl = r.to_turtle().expect("to_turtle");
    let back: Vec<_> = TurtleParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("回读解析");
    assert_eq!(back.len(), r.to_quads().len(), "roundtrip 三元组数守恒");
    assert!(back.iter().any(|q| q.p == sh("conforms")));
}

// 覆盖:测试设计§2.3 SHC-054（to_sparql_json：head.vars 七列 + head.conforms + bindings）
#[test]
fn shc054_to_sparql_json() {
    let r = violating_report();
    let j = r.to_sparql_json();
    assert_eq!(j["head"]["conforms"], serde_json::json!(false));
    let vars = j["head"]["vars"].as_array().expect("vars");
    assert_eq!(vars.len(), 7);
    let rows = j["results"]["bindings"].as_array().expect("bindings");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["focusNode"],
        serde_json::json!({"type":"uri","value":format!("{EX}A")})
    );
    assert_eq!(
        rows[0]["resultPath"],
        serde_json::json!({"type":"uri","value":format!("{EX}p")})
    );
    assert_eq!(
        rows[0]["sourceConstraintComponent"],
        serde_json::json!({"type":"uri","value":sh("MinCountConstraintComponent").0})
    );
    // 复合 path → literal canonical 串（ADR-F6）
    let r2 = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :b .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path ( :p :q ) ; sh:minCount 2 .\n"
        ),
    );
    let j2 = r2.to_sparql_json();
    let path_cell = &j2["results"]["bindings"][0]["resultPath"];
    assert_eq!(path_cell["type"], serde_json::json!("literal"));
    assert!(path_cell["value"]
        .as_str()
        .expect("canonical")
        .starts_with("SEQ("));
}
