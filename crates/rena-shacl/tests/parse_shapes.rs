//! shapes 图解析正反例（批 F T1；详设 §3.3.7① 解析期良构检查）

use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_shacl::constraint::{Constraint, NodeKind};
use rena_shacl::error::ShaclError;
use rena_shacl::shape::property_shape::PathExpr;
use rena_shacl::shape::target::Target;
use rena_shacl::shape::{sh, ShapesGraph};

const EX: &str = "http://ex.org/";

fn parse_quads(ttl: &str) -> Vec<Quad> {
    TurtleParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("turtle 解析")
}

fn shapes(ttl: &str) -> ShapesGraph {
    ShapesGraph::from_quads(&parse_quads(ttl)).expect("shapes 解析")
}

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

// 覆盖:测试设计§2.3 SHC-001~040（解析侧：NodeShape 识别 + target/约束参数）
#[test]
fn shc_parse_node_shape_with_targets_and_params() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S a sh:NodeShape ; sh:targetNode :A ; sh:targetClass :C ;\n\
         \x20 sh:targetSubjectsOf :p ; sh:targetObjectsOf :q ;\n\
         \x20 sh:minCount 1 ; sh:hasValue :v ; sh:class :C ; sh:nodeKind sh:IRI .\n"
    ));
    assert_eq!(sg.len(), 1);
    let s = &sg.shapes()[0];
    assert_eq!(s.id, nn("S"));
    assert!(s.path.is_none());
    assert_eq!(
        s.targets,
        vec![
            Target::Node(nn("A")),
            Target::Class(nn("C")),
            Target::SubjectsOf(NamedNode::new(format!("{EX}p"))),
            Target::ObjectsOf(NamedNode::new(format!("{EX}q"))),
        ]
    );
    assert!(s.constraints.contains(&Constraint::MinCount(1)));
    assert!(s.constraints.contains(&Constraint::HasValue(nn("v"))));
    assert!(s
        .constraints
        .contains(&Constraint::Class(vec![NamedNode::new(format!("{EX}C"))])));
    assert!(s
        .constraints
        .contains(&Constraint::NodeKind(vec![NodeKind::Iri])));
}

// 覆盖:测试设计§2.3 SHC-035~036（解析侧：PropertyShape + Predicate path）
#[test]
fn shc_parse_property_shape_predicate_path() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S a sh:NodeShape ; sh:targetClass :C ; sh:property :PS .\n\
         :PS sh:path :p ; sh:minCount 1 ; sh:maxCount 2 .\n"
    ));
    assert_eq!(sg.len(), 2);
    let ps = sg.get(&nn("PS")).expect("property shape 应被引用识别");
    assert_eq!(
        ps.path,
        Some(PathExpr::Predicate(NamedNode::new(format!("{EX}p"))))
    );
    let host = sg.get(&nn("S")).expect("host");
    assert_eq!(host.property_shapes, vec![nn("PS")]);
}

// 覆盖:SHACL 1.1 §2.3 path 六式之 inverse/alternative（ADR-F4 范围）
#[test]
fn shc_parse_path_inverse_and_alternative() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S1 sh:path [ sh:inversePath :p ] ; sh:targetNode :A .\n\
         :S2 sh:path [ sh:alternativePath ( :p :q ) ] ; sh:targetNode :B .\n"
    ));
    let s1 = sg.get(&nn("S1")).expect("S1");
    assert_eq!(
        s1.path,
        Some(PathExpr::Inverse(Box::new(PathExpr::Predicate(
            NamedNode::new(format!("{EX}p"))
        ))))
    );
    let s2 = sg.get(&nn("S2")).expect("S2");
    assert_eq!(
        s2.path,
        Some(PathExpr::Alternative(vec![
            PathExpr::Predicate(NamedNode::new(format!("{EX}p"))),
            PathExpr::Predicate(NamedNode::new(format!("{EX}q"))),
        ]))
    );
}

// 覆盖:SHACL 1.1 §2.3 path 六式之 sequence/zeroOrMore
#[test]
fn shc_parse_path_sequence_zero_or_more() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S1 sh:path ( :p :q ) ; sh:targetNode :A .\n\
         :S2 sh:path [ sh:zeroOrMorePath :p ] ; sh:targetNode :B .\n"
    ));
    assert_eq!(
        sg.get(&nn("S1")).expect("S1").path,
        Some(PathExpr::Sequence(vec![
            PathExpr::Predicate(NamedNode::new(format!("{EX}p"))),
            PathExpr::Predicate(NamedNode::new(format!("{EX}q"))),
        ]))
    );
    assert_eq!(
        sg.get(&nn("S2")).expect("S2").path,
        Some(PathExpr::ZeroOrMore(Box::new(PathExpr::Predicate(
            NamedNode::new(format!("{EX}p"))
        ))))
    );
}

// 覆盖:SHACL 1.1 §2.3 path 六式之 oneOrMore/zeroOrOne
#[test]
fn shc_parse_path_one_or_more_zero_or_one() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S1 sh:path [ sh:oneOrMorePath :p ] ; sh:targetNode :A .\n\
         :S2 sh:path [ sh:zeroOrOnePath :p ] ; sh:targetNode :B .\n"
    ));
    assert!(matches!(
        sg.get(&nn("S1")).expect("S1").path,
        Some(PathExpr::OneOrMore(_))
    ));
    assert!(matches!(
        sg.get(&nn("S2")).expect("S2").path,
        Some(PathExpr::ZeroOrOne(_))
    ));
}

// 覆盖:ADR-F2 实测取证 5（path-strange-001/002：rdf:first 列表优先，inversePath 臂忽略 + WARN）
#[test]
fn shc_parse_strange_path_list_precedence() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
         :S sh:path [ rdf:first :p ; rdf:rest [ rdf:first :q ; rdf:rest rdf:nil ] ;\n\
         \x20     sh:inversePath :p ] ; sh:targetNode :A .\n"
    ));
    assert_eq!(
        sg.get(&nn("S")).expect("S").path,
        Some(PathExpr::Sequence(vec![
            PathExpr::Predicate(NamedNode::new(format!("{EX}p"))),
            PathExpr::Predicate(NamedNode::new(format!("{EX}q"))),
        ])),
        "strange path：列表优先，inversePath 臂忽略"
    );
    assert!(
        sg.warnings().iter().any(|w| w.contains("strange path")),
        "多谓语并存须记 WARN"
    );
}

// 覆盖:详设§3.3.7① 良构检查——sh:property 引用的形状缺 sh:path → MalformedShape
#[test]
fn shc_parse_rejects_property_ref_without_path() {
    let r = ShapesGraph::from_quads(&parse_quads(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S a sh:NodeShape ; sh:targetNode :A ; sh:property :PS .\n\
         :PS sh:minCount 1 .\n"
    )));
    assert!(
        matches!(r, Err(ShaclError::MalformedShape(_))),
        "缺 sh:path 应 MalformedShape: {r:?}"
    );
}

// 覆盖:详设§3.3.7① 良构检查——sh:minCount 非整数字面量 → MalformedShape
#[test]
fn shc_parse_rejects_non_integer_count() {
    let r = ShapesGraph::from_quads(&parse_quads(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:path :p ; sh:minCount \"abc\" .\n"
    )));
    assert!(matches!(r, Err(ShaclError::MalformedShape(_))));
}

// 覆盖:详设§3.3.7① 良构检查——同一形状多个 sh:path → MalformedShape
#[test]
fn shc_parse_rejects_multiple_paths() {
    let r = ShapesGraph::from_quads(&parse_quads(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:path :p ; sh:path :q .\n"
    )));
    assert!(matches!(r, Err(ShaclError::MalformedShape(_))));
}

// 覆盖:详设§3.3.10——deactivated/severity/message 解析
#[test]
fn shc_parse_deactivated_severity_messages() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S a sh:NodeShape ; sh:targetNode :A ; sh:deactivated true ;\n\
         \x20 sh:severity sh:Warning ; sh:message \"hint\"@en ; sh:in ( :A ) .\n"
    ));
    let s = &sg.shapes()[0];
    assert!(s.deactivated);
    assert_eq!(s.severity, sh("Warning"));
    assert_eq!(
        s.messages,
        vec![Literal {
            lexical: "hint".into(),
            datatype: None,
            lang: Some("en".into()),

            dir: None,
        }]
    );
    // 默认 severity = sh:Violation
    let sg2 = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :T sh:targetNode :A ; sh:minCount 1 .\n"
    ));
    assert_eq!(sg2.shapes()[0].severity, sh("Violation"));
}

// 覆盖:ADR-F4——and/or/xone 列表 + qualified 参数合并（qualifiedValueShape+min/max+disjoint）
#[test]
fn shc_parse_logical_lists_and_qualified_merge() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:targetNode :A ; sh:and ( :B :C ) ; sh:or ( :B ) ; sh:xone ( :B :C ) ;\n\
         \x20 sh:not :B ; sh:qualifiedValueShape :Q ; sh:qualifiedMinCount 1 ;\n\
         \x20 sh:qualifiedMaxCount 3 ; sh:qualifiedValueShapesDisjoint true .\n"
    ));
    let s = sg.get(&nn("S")).expect("S");
    assert!(s
        .constraints
        .contains(&Constraint::And(vec![nn("B"), nn("C")])));
    assert!(s.constraints.contains(&Constraint::Or(vec![nn("B")])));
    assert!(s
        .constraints
        .contains(&Constraint::Xone(vec![nn("B"), nn("C")])));
    assert!(s.constraints.contains(&Constraint::Not(nn("B"))));
    assert!(s.constraints.contains(&Constraint::QualifiedValueShape {
        shape: nn("Q"),
        min: Some(1),
        max: Some(3),
        disjoint: true,
    }));
}

// 覆盖:spec §4.6 + 套件 qualified-001-shapes.ttl（approved 正是此形态）——
// 无 sh:qualifiedValueShape 的 qualified 参数静默不生效：不产组件、不报错、记 WARN（C3）
#[test]
fn shc_parse_qualified_params_without_value_shape_ignored() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:targetNode :A ; sh:qualifiedMinCount 1 ; sh:qualifiedMaxCount 2 ;\n\
         \x20 sh:qualifiedValueShapesDisjoint true .\n"
    ));
    let s = &sg.shapes()[0];
    assert!(
        !s.constraints
            .iter()
            .any(|c| matches!(c, Constraint::QualifiedValueShape { .. })),
        "无 qualifiedValueShape → 不产组件（qualified-001 背书）"
    );
    assert!(
        sg.warnings().iter().any(|w| w.contains("qualified")),
        "参数忽略须记 WARN"
    );
}

// 覆盖:详设§3.3.10——未知 sh: 谓语忽略 + WARN；sh:rule 等已落地结构谓语不产约束且不误报未知 WARN
#[test]
fn shc_parse_unknown_sh_predicates_warn() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:targetNode :A ; sh:minCount 1 ;\n\
         \x20 sh:sparql [ sh:select \"SELECT ...\" ] ; sh:rule [] ; sh:unknownShaclProp [] .\n"
    ));
    let s = &sg.shapes()[0];
    assert!(s.constraints.contains(&Constraint::MinCount(1)));
    assert!(
        s.constraints
            .iter()
            .any(|c| matches!(c, Constraint::SparqlSelect { .. })),
        "sh:sparql 产 SparqlSelect 约束（批 N T2 落地）"
    );
    assert_eq!(
        s.constraints.len(),
        2,
        "sh:rule 与未知 sh: 谓语均不产约束组件"
    );
    assert!(
        sg.warnings().iter().any(|w| w.contains("unknownShaclProp")),
        "未知 sh: 谓语忽略须记 WARN"
    );
}

// 覆盖:详设§3.3.10——空 shapes 图
#[test]
fn shc_parse_empty_graph_is_empty() {
    let sg = ShapesGraph::from_quads(&[]).expect("empty");
    assert!(sg.is_empty());
    assert_eq!(sg.len(), 0);
}

// 覆盖:批 F T1 质量评审 Important1（path 自引用成环 → MalformedShape 非栈溢出）
#[test]
fn shc_parse_path_cycle_rejected() {
    let r = ShapesGraph::from_quads(&parse_quads(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:path _:b ; sh:targetNode :A .\n\
         _:b sh:inversePath _:b .\n"
    )));
    assert!(
        matches!(r, Err(ShaclError::MalformedShape(_))),
        "path 自引用成环应 MalformedShape（非栈溢出）: {r:?}"
    );
}

// 覆盖:批 F T5 bug 修复回归（path DAG 重复引用合法正例）
// `sh:path ( _:pinv _:pinv )`（_:pinv 为 `[ sh:inversePath :p ]`）是 DAG 重复引用
// 非成环，应解析为 Sequence 含两个相同 Inverse 且不 MalformedShape
// （path-complex-002 approved 的 sh:resultPath 正是此形态背书）。
#[test]
fn shc_parse_path_dag_repeated_reference_ok() {
    let sg = shapes(&format!(
        "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         :S sh:path ( _:pinv _:pinv ) ; sh:targetNode :A .\n\
         _:pinv sh:inversePath :p .\n"
    ));
    let inverse = || {
        PathExpr::Inverse(Box::new(PathExpr::Predicate(NamedNode::new(format!(
            "{EX}p"
        )))))
    };
    assert_eq!(
        sg.get(&nn("S")).expect("S").path,
        Some(PathExpr::Sequence(vec![inverse(), inverse()])),
        "DAG 重复引用 → Sequence 含两个相同 Inverse（path-complex-002 背书）"
    );
}
