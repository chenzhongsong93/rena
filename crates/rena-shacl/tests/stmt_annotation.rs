//! 语句级注解语义（批 R T2，ADR-R4 / v2-D）：RDF 1.2 reifier 注解（`{| |}`）消费面——
//! 语句级 sh:deactivated（约束语句/sh:property 引用语句跳过）+ 语句级 sh:severity/
//! sh:message 注解覆写结果字段 + sh:reifierShape（ReifierShapeConstraintComponent，
//! 含 sh:reificationRequired）+ sh:expression/sh:nodeByExpression 约束位
//! （求值面批 R T5 落地，ADR-R6）。

mod common;

use common::{validate_str, validate_str_star};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::shape::sh;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";
const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

// 覆盖:测试设计§2.3 SHC-072（语句级 sh:deactivated true → 该约束语句跳过；
// 对照组无注解 → 违例照常。套件锚 core/misc/deactivated-003）
#[test]
fn shc072_stmt_deactivated_constraint_skipped() {
    let data = &format!("@prefix : <{EX}> .\n:A :p 1 .\n");
    // 注解形态：sh:datatype xsd:integer 语句被 {| sh:deactivated true |} 注解 →
    // 该约束实例不产出（:A 为 IRI 非 integer 字面量，本必违例）
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ;\n  sh:datatype xsd:integer {{| sh:deactivated true |}} .\n"
    );
    let r = validate_str_star(data, shapes);
    assert!(r.conforms, "语句级 deactivated 注解后约束不执行: {r:?}");

    // 对照：同形无注解 → datatype 违例照常产出（注解索引不扰动零注解路径）
    let shapes_plain = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:datatype xsd:integer .\n"
    );
    let r2 = validate_str(data, shapes_plain);
    assert!(!r2.conforms, "无注解对照组应产 datatype 违例");
    assert_eq!(
        r2.results[0].source_constraint_component,
        sh("DatatypeConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-073（sh:property 引用语句级 deactivated → 嵌套形状不执行；
// deactivated-003 第二臂）
#[test]
fn shc073_stmt_deactivated_property_ref_skipped() {
    // :A 无 :p 值——:PS 若执行必产 minCount 违例；sh:property 语句被 deactivated 注解 → 跳过
    let data = &format!("@prefix : <{EX}> .\n:A a :Thing .\n");
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ;\n  sh:property :PS {{| sh:deactivated true |}} .\n:PS a sh:PropertyShape ; sh:path :p ; sh:minCount 1 .\n"
    );
    let r = validate_str_star(data, shapes);
    assert!(
        r.conforms,
        "sh:property 语句级 deactivated 后嵌套形状不执行: {r:?}"
    );

    // 对照：无注解 → minCount 违例照常
    let shapes_plain = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:property :PS .\n:PS a sh:PropertyShape ; sh:path :p ; sh:minCount 1 .\n"
    );
    let r2 = validate_str(data, shapes_plain);
    assert!(!r2.conforms, "无注解对照组应产 minCount 违例");
}

// 覆盖:测试设计§2.3 SHC-074（语句级 sh:severity 注解覆写结果 resultSeverity——
// 优先级高于 shape 级 sh:severity；套件锚 core/misc/severity-003）
#[test]
fn shc074_stmt_severity_annotation_overrides() {
    let data = &format!("@prefix : <{EX}> .\n:A :p 1 .\n");
    // 语句注解 sh:Warning（shape 级默认 Violation）→ 结果 severity = Warning
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ;\n  sh:datatype xsd:integer {{| sh:severity sh:Warning |}} .\n"
    );
    let r = validate_str_star(data, shapes);
    assert!(!r.conforms, "违例仍产出（任何 result 即不 conforms，C1）");
    assert_eq!(r.results.len(), 1);
    assert_eq!(
        r.results[0].severity,
        sh("Warning"),
        "语句级 severity 注解覆写结果 severity"
    );

    // 优先级：shape 级 sh:severity sh:Info + 语句级 sh:Warning → 语句级胜出
    let shapes_both = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:severity sh:Info ;\n  sh:datatype xsd:integer {{| sh:severity sh:Warning |}} .\n"
    );
    let r2 = validate_str_star(data, shapes_both);
    assert_eq!(
        r2.results[0].severity,
        sh("Warning"),
        "语句级 severity 优先于 shape 级"
    );
}

// 覆盖:测试设计§2.3 SHC-075（语句级 sh:message 注解覆写结果 resultMessage——
// 覆写不追加；含 lang 字面量保真。套件锚 core/misc/message-002）
#[test]
fn shc075_stmt_message_annotation_overrides() {
    let data = &format!("@prefix : <{EX}> .\n:A :p 1 .\n");
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:message \"shape msg\" ;\n  sh:datatype xsd:integer {{| sh:message \"stmt msg\"@en |}} .\n"
    );
    let r = validate_str_star(data, shapes);
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1);
    let expect = Literal {
        lexical: "stmt msg".into(),
        datatype: None,
        lang: Some("en".into()),
        dir: None,
    };
    assert!(
        r.results[0].messages.contains(&expect),
        "语句级 message 注解进 resultMessage: {:?}",
        r.results[0].messages
    );
    assert!(
        !r.results[0]
            .messages
            .iter()
            .any(|m| m.lexical == "shape msg"),
        "覆写语义：shape 级 message 被语句注解替换，不追加"
    );
}

// 覆盖:测试设计§2.3 SHC-076（sh:reifierShape——值三元组的 reifier 节点 conform → 无违例；
// 套件锚 core/property/reifierShape-001 合规臂）
#[test]
fn shc076_reifier_shape_conforming_reifier_passes() {
    let data = &format!("@prefix : <{EX}> .\n:A :p \"v\" {{| :q true |}} .\n");
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:RS a sh:NodeShape ; sh:property :RSB .\n:RSB sh:path :q ; sh:in ( true ) .\n:S a sh:NodeShape ; sh:targetNode :A ; sh:property :SP .\n:SP sh:path :p ; sh:reifierShape :RS .\n"
    );
    let r = validate_str_star(data, shapes);
    assert!(r.conforms, "reifier 节点 conform → 无违例: {r:?}");
}

// 覆盖:测试设计§2.3 SHC-077（reifier 节点不 conform → 违例；
// 字段锚：component/focus/value/resultPath/sourceShape——reifierShape-001 违例臂）
#[test]
fn shc077_reifier_shape_nonconforming_reifier_violates() {
    let data = &format!("@prefix : <{EX}> .\n:A :p \"v\" {{| :q false |}} .\n");
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:RS a sh:NodeShape ; sh:property :RSB .\n:RSB sh:path :q ; sh:in ( true ) .\n:S a sh:NodeShape ; sh:targetNode :A ; sh:property :SP .\n:SP sh:path :p ; sh:reifierShape :RS .\n"
    );
    let r = validate_str_star(data, shapes);
    assert!(!r.conforms, "reifier :q false 不在 in ( true ) → 违例");
    assert_eq!(r.results.len(), 1, "每失败 reifier 一条违例");
    let res = &r.results[0];
    assert_eq!(
        res.source_constraint_component,
        sh("ReifierShapeConstraintComponent")
    );
    assert_eq!(res.focus_node, nn("A"));
    assert_eq!(
        res.value,
        Some(Term::Literal(Literal {
            lexical: "v".into(),
            datatype: None,
            lang: None,
            dir: None,
        }))
    );
    assert_eq!(
        res.result_path,
        Some(rena_shacl::shape::property_shape::PathExpr::Predicate(
            NamedNode::new(format!("{EX}p"))
        ))
    );
    assert_eq!(res.source_shape, nn("SP"));
}

// 覆盖:测试设计§2.3 SHC-078（sh:reificationRequired true——值三元组无 reifier →
// 值本身违例；有 reifier 且 conform → 无违例。套件锚 reifierShape-002）
#[test]
fn shc078_reification_required_without_reifier_violates() {
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:RS a sh:NodeShape ; sh:property :RSB .\n:RSB sh:path :q .\n:S a sh:NodeShape ; sh:targetNode :A ; sh:property :SP .\n:SP sh:path :p ; sh:reifierShape :RS ; sh:reificationRequired true .\n"
    );
    // 无注解块 → 值三元组无 reifier → 违例
    let data_bare = &format!("@prefix : <{EX}> .\n:A :p \"v\" .\n");
    let r = validate_str_star(data_bare, shapes);
    assert!(!r.conforms, "reificationRequired 且无 reifier → 违例");
    assert_eq!(r.results.len(), 1);
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("ReifierShapeConstraintComponent")
    );

    // 有注解块（reifier conform——:RSB 无约束恒 conforms）→ 无违例
    let data_ann = &format!("@prefix : <{EX}> .\n:A :p \"v\" {{| :q true |}} .\n");
    let r2 = validate_str_star(data_ann, shapes);
    assert!(
        r2.conforms,
        "reifier 存在且 conform → reificationRequired 不产违例: {r2:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-079（sh:expression 约束位解析落地——Constraint::Expression 变体；
// 求值面批 R T5 落地前为 fail-closed 占位，T5 起按实现语义翻转：常量表达式非真值 → 值违例）
#[test]
fn shc079_expression_constraint_evaluated_violation() {
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:expression <http://ex.org/expr> .\n"
    );
    let sg = rena_shacl::shape::ShapesGraph::from_quads(&common::parse_quads(shapes))
        .expect("sh:expression 解析不报错");
    let s = sg.get(&nn("S")).expect("shape S");
    assert!(
        s.constraints
            .iter()
            .any(|c| matches!(c, rena_shacl::constraint::Constraint::Expression(_))),
        "sh:expression 解析为 Constraint::Expression: {:?}",
        s.constraints
    );
    // 求值面（批 R T5，ADR-R6）：常量表达式 :expr 求值 = [:expr]，非真值字面量
    // → 值违例（node 形状值节点 = focus；sourceConstraint = 表达式项本身）
    let data = &format!("@prefix : <{EX}> .\n:A :p 1 .\n");
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in common::parse_quads(data) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("default_graph");
    let r = CoreValidator::new()
        .validate(&g, &sg)
        .expect("sh:expression 求值已落地不 Err");
    assert!(!r.conforms, "常量表达式非真值 → conforms=false: {r:?}");
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].focus_node, nn("A"));
    assert_eq!(r.results[0].value, Some(nn("A")));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("ExpressionConstraintComponent")
    );
    assert_eq!(r.results[0].source_constraint, Some(nn("expr")));
}

// 覆盖:测试设计§2.3 SHC-080（sh:nodeByExpression 同臂——Constraint::NodeByExpression
// 解析 + fail-closed Err；批 R T5 起根因 = 派生形状 :nbe 未解析 fail-closed，
// 断言形态不变）
#[test]
fn shc080_node_by_expression_constraint_parsed_fail_closed() {
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:nodeByExpression <http://ex.org/nbe> .\n"
    );
    let sg = rena_shacl::shape::ShapesGraph::from_quads(&common::parse_quads(shapes))
        .expect("sh:nodeByExpression 解析不报错");
    let s = sg.get(&nn("S")).expect("shape S");
    assert!(
        s.constraints
            .iter()
            .any(|c| matches!(c, rena_shacl::constraint::Constraint::NodeByExpression(_))),
        "sh:nodeByExpression 解析为 Constraint::NodeByExpression: {:?}",
        s.constraints
    );
    let data = &format!("@prefix : <{EX}> .\n:A :p 1 .\n");
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in common::parse_quads(data) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("default_graph");
    let outcome = CoreValidator::new().validate(&g, &sg);
    assert!(
        matches!(outcome, Err(rena_shacl::error::ShaclError::EvalError(_))),
        "sh:nodeByExpression 求值未实现须 fail-closed Err: {outcome:?}"
    );
}

// 覆盖:SHC-072 反向锚（零注解路径零变化铁线）——shape 级 deactivated/severity/message
// 行为不扰动（1.1 语义双轨并存）
#[test]
fn shc072b_shape_level_semantics_untouched() {
    let data = &format!("@prefix : <{EX}> .\n:A :p 1 .\n");
    // shape 级 deactivated 仍整体跳过
    let shapes = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:deactivated true ; sh:datatype xsd:integer .\n"
    );
    let r = validate_str(data, shapes);
    assert!(r.conforms, "shape 级 deactivated 双轨并存不扰动");
    // shape 级 severity/message 无注解时保持形状值
    let shapes2 = &format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:severity sh:Info ; sh:message \"m\" ; sh:datatype xsd:integer .\n"
    );
    let r2 = validate_str(data, shapes2);
    assert_eq!(r2.results[0].severity, sh("Info"));
    assert_eq!(r2.results[0].messages[0].lexical, "m");
}
