//! 批 R T5（v2-D/E，ADR-R6/R7）：SHACL 1.2 core 新组件族（singleLine/minListLength/
//! maxListLength/memberShape/uniqueMembers/uniqueValuesFor/subsetOf/rootClass/someValue/
//! closed ByTypes）+ 新形态（sh:Debug/sh:Trace severity + conforms 口径 + conformanceDisallows
//! runner 语义 + sh:targetWhere/sh:shape/ShapeClass 三 target 形态）+ 约束位表达式组件
//! （sh:expression/sh:nodeByExpression eval 接通 T3 求值器）。SHC-120~141。

mod common;

use common::{parse_quads, validate_str};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::error::ShaclError;
use rena_shacl::report::{ValidationReport, ValidationResult};
use rena_shacl::shape::{sh, ShapesGraph};
use rena_shacl::w3c::{compare_report, ExpectedReport};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";
const PRE: &str = "@prefix : <http://ex.org/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

fn lit(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// validate 保留 Result（fail-closed Err 面测试用；common::validate_str 内部 expect）
fn validate_res(data: &str, shapes: &str) -> Result<ValidationReport, ShaclError> {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in parse_quads(data) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&parse_quads(shapes)).expect("shapes 解析");
    let g = ds.default_graph().expect("default_graph");
    CoreValidator::new().validate(&g, &sg)
}

// SHC-120：sh:singleLine——\f/\n/\r/\v 四换行符逐员违例（spec 正则 [\f\r\n\v] 实证面）；
// 无换行值过；sh:singleLine false 不产约束（singleLine-001 comment 形状锚）
#[test]
fn shc120_single_line_break_chars() {
    let data = format!(
        "{PRE}:F a :T ; rdfs:label \"bad\\fF\" .
:N a :T ; rdfs:label \"bad\\nN\" .
:R a :T ; rdfs:label \"bad\\rR\" .
:V a :T ; rdfs:label \"bad\\u000BV\" .
:ok a :T ; rdfs:label \"fine\" ; rdfs:comment \"\"\"multi
line\"\"\" .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetClass :T ;
  sh:property [ sh:path rdfs:label ; sh:singleLine true ] ;
  sh:property [ sh:path rdfs:comment ; sh:singleLine false ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 4, "四换行符各一违例: {:?}", r.results);
    assert!(r
        .results
        .iter()
        .all(|x| x.source_constraint_component == sh("SingleLineConstraintComponent")));
    assert!(
        r.results.iter().all(|x| x.value.is_some()),
        "违例带 sh:value"
    );
    assert!(!r.conforms);
}

// SHC-121：sh:minListLength/sh:maxListLength——非表/nil 空表/长度边界三态
// （minListLength-001/maxListLength-001 语义锁：非表 = 违例 value=节点本身）
#[test]
fn shc121_list_length_bounds() {
    let data = format!(
        "{PRE}:len2 rdf:first 1 ; rdf:rest ( 2 ) .
:len3 rdf:first 1 ; rdf:rest ( 2 3 ) .
:notAList rdfs:label \"x\" .
"
    );
    let shapes = format!(
        "{PRE}:MinS a sh:NodeShape ; sh:minListLength 1 ;
  sh:targetNode :len2, :notAList, rdf:nil .
:MaxS a sh:NodeShape ; sh:maxListLength 2 ;
  sh:targetNode :len2, :len3, :notAList, rdf:nil .
"
    );
    let r = validate_str(&data, &shapes);
    // minListLength 1：notAList + rdf:nil 两违例；maxListLength 2：len3 + notAList 两违例
    assert_eq!(r.results.len(), 4, "{:?}", r.results);
    let has = |focus: Term, comp: &str| {
        r.results.iter().any(|x| {
            x.focus_node == focus
                && x.source_constraint_component == sh(comp)
                && x.value.as_ref() == Some(&focus)
        })
    };
    assert!(has(nn("notAList"), "MinListLengthConstraintComponent"));
    assert!(has(
        Term::NamedNode(rena_shacl::shape::rdf_nn("nil")),
        "MinListLengthConstraintComponent"
    ));
    assert!(has(nn("len3"), "MaxListLengthConstraintComponent"));
    assert!(has(nn("notAList"), "MaxListLengthConstraintComponent"));
}

// SHC-122：sh:memberShape——成员逐个 conforms；成员违例产 sh:detail（内层结果），
// 畸形表/环表/无结构节点违例无 detail（memberShape-001 六形态语义锁）
#[test]
fn shc122_member_shape_details_and_malformed() {
    let data = format!(
        "{PRE}:good rdf:first :A ; rdf:rest ( :B ) .
:bad rdf:first :A ; rdf:rest ( \"Bob\" ) .
:noRest rdf:first :A .
:cyc1 rdf:first :A ; rdf:rest :cyc2 .
:cyc2 rdf:first :B ; rdf:rest :cyc1 .
"
    );
    let shapes = format!(
        "{PRE}:IriS a sh:NodeShape ; sh:nodeKind sh:IRI .
:S a sh:NodeShape ; sh:memberShape :IriS ;
  sh:targetNode :good, :bad, :noRest, :cyc1 .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(
        r.results.len(),
        3,
        "good 合规、bad/noRest/cyc1 各一: {:?}",
        r.results
    );
    let bad = r
        .results
        .iter()
        .find(|x| x.focus_node == nn("bad"))
        .expect("bad 违例");
    assert_eq!(
        bad.source_constraint_component,
        sh("MemberShapeConstraintComponent")
    );
    assert_eq!(
        bad.detail.len(),
        1,
        "成员违例携带内层 detail: {:?}",
        bad.detail
    );
    assert_eq!(bad.detail[0].focus_node, lit("Bob"));
    assert_eq!(
        bad.detail[0].source_constraint_component,
        sh("NodeKindConstraintComponent")
    );
    for f in ["noRest", "cyc1"] {
        let v = r
            .results
            .iter()
            .find(|x| x.focus_node == nn(f))
            .unwrap_or_else(|| panic!("{f} 违例"));
        assert!(v.detail.is_empty(), "畸形表违例无 detail（{f}）");
    }
}

// SHC-123：sh:uniqueMembers——重复成员违例 + detail 逐重复值（唯一成员各一条）；
// 空表过；非表违例无 detail（uniqueMembers-001 语义锁）
#[test]
fn shc123_unique_members_dup_details() {
    let data = format!(
        "{PRE}:dup rdf:first \"coffee\" ; rdf:rest ( \"tea\" \"coffee\" \"tea\" \"tea\" ) .
:notAList rdfs:label \"x\" .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:uniqueMembers true ;
  sh:targetNode :dup, rdf:nil, :notAList .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "{:?}", r.results);
    let dup = r
        .results
        .iter()
        .find(|x| x.focus_node == nn("dup"))
        .expect("dup 违例");
    assert_eq!(
        dup.source_constraint_component,
        sh("UniqueMembersConstraintComponent")
    );
    let mut dv: Vec<&Term> = dup.detail.iter().filter_map(|d| d.value.as_ref()).collect();
    dv.sort_by_key(|t| format!("{t:?}"));
    assert_eq!(dv, vec![&lit("coffee"), &lit("tea")], "重复值各一 detail");
    assert!(dup.detail.iter().all(|d| d.focus_node == nn("dup")));
    let na = r
        .results
        .iter()
        .find(|x| x.focus_node == nn("notAList"))
        .expect("notAList 违例");
    assert!(na.detail.is_empty());
}

// SHC-124：sh:uniqueValuesFor 单属性——跨 focus 全局唯一：重复值双方各一违例
// （无 sh:value/sh:resultPath）；非目标节点的同值不参与（uniqueValuesFor-001 锚）
#[test]
fn shc124_unique_values_for_single_property() {
    let data = format!(
        "{PRE}:a a :T ; :id \"001\" .
:b a :T ; :id \"002\" .
:c a :T ; :id \"DUP\" .
:d a :T ; :id \"DUP\" .
:unrelated :id \"002\" .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetClass :T ; sh:uniqueValuesFor :id .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "仅 :c/:d 违例: {:?}", r.results);
    assert!(r.results.iter().all(|x| {
        x.source_constraint_component == sh("UniqueValuesForConstraintComponent")
            && x.value.is_none()
            && x.result_path.is_none()
            && (x.focus_node == nn("c") || x.focus_node == nn("d"))
    }));
}

// SHC-125：sh:uniqueValuesFor 复合键（列表参数）：键元组全等才算重复；
// 任一属性缺席 → 该 focus 无键不参与（uniqueValuesFor-002 锚 + 缺席语义锁）
#[test]
fn shc125_unique_values_for_composite_key() {
    let data = format!(
        "{PRE}:i1 a :T ; :a 1 ; :b 2 .
:i2 a :T ; :a 1 ; :b 3 .
:i3 a :T ; :a 1 ; :b 2 .
:i4 a :T ; :a 1 .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetClass :T ; sh:uniqueValuesFor ( :a :b ) .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "仅 :i1/:i3 复合键重复: {:?}", r.results);
    assert!(r
        .results
        .iter()
        .all(|x| x.focus_node == nn("i1") || x.focus_node == nn("i3")));
}

// SHC-126：sh:subsetOf——值集须 ⊆ focus 上指定属性/路径序列可达值集；
// 越集成员逐员违例 value=该成员（subsetOf-001/002 双形态锁）
#[test]
fn shc126_subset_of_single_and_sequence() {
    let data = format!(
        "{PRE}:x :p1 \"A\", \"B\" ; :p2 \"A\" .
:y :q1 \"A\", \"C\" ; :q2 [ :q3 \"A\" ] .
"
    );
    let shapes = format!(
        "{PRE}:S1 a sh:NodeShape ; sh:targetNode :x ;
  sh:property [ sh:path :p1 ; sh:subsetOf :p2 ] .
:S2 a sh:NodeShape ; sh:targetNode :y ;
  sh:property [ sh:path :q1 ; sh:subsetOf ( :q2 :q3 ) ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "{:?}", r.results);
    let bx = r
        .results
        .iter()
        .find(|x| x.focus_node == nn("x"))
        .expect("x 违例");
    assert_eq!(bx.value.as_ref(), Some(&lit("B")));
    assert_eq!(
        bx.source_constraint_component,
        sh("SubsetOfConstraintComponent")
    );
    let cy = r
        .results
        .iter()
        .find(|x| x.focus_node == nn("y"))
        .expect("y 违例");
    assert_eq!(cy.value.as_ref(), Some(&lit("C")));
}

// SHC-127：sh:rootClass——值节点（类）须在 root 的 rdfs:subClassOf 子孙闭包内
// （含自反）；闭包外类/非 IRI 值违例 value=该值（rootClass-001 语义锁）
#[test]
fn shc127_root_class_closure() {
    let data = format!(
        "{PRE}:Animal a rdfs:Class .
:Mammal rdfs:subClassOf :Animal .
:Dog rdfs:subClassOf :Mammal .
:Plant a rdfs:Class .
:zoo :holds :Animal, :Dog, :Plant, \"notaclass\" .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetNode :zoo ;
  sh:property [ sh:path :holds ; sh:rootClass :Animal ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "Plant + 字面量违例: {:?}", r.results);
    assert!(r.results.iter().all(|x| {
        x.source_constraint_component == sh("RootClassConstraintComponent")
            && matches!(x.value.as_ref(), Some(v) if *v == nn("Plant") || *v == lit("notaclass"))
    }));
}

// SHC-128：sh:someValue——至少一个值合规内嵌形状即过；无一合规产一条违例
// （无 sh:value，someValue-001 锚）
#[test]
fn shc128_some_value() {
    let data = format!(
        "{PRE}:donald a :Duck . :eliza a :Cow .
:alice :tends :eliza .
:bob :tends :donald, :eliza .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetNode :alice, :bob ;
  sh:property [ sh:path :tends ; sh:someValue [ sh:class :Duck ] ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let v = &r.results[0];
    assert_eq!(v.focus_node, nn("alice"));
    assert_eq!(
        v.source_constraint_component,
        sh("SomeValueConstraintComponent")
    );
    assert!(v.value.is_none(), "someValue 违例无 sh:value");
}

// SHC-129：sh:closed sh:ByTypes——允许谓语 = 按类型适用的全部形状（隐式类/targetClass
// + rdfs:subClassOf 闭包）声明 path 并集 + sh:node 链传递穿透 + rdf:type 恒豁免
// （closed-003/004 语义锁）；越权三元组逐条违例（resultPath=谓语 value=宾语）
#[test]
fn shc129_closed_by_types() {
    let data = format!(
        "{PRE}:Root a rdfs:Class .
:Sub a rdfs:Class ; rdfs:subClassOf :Root .
:i a :Root ; :sub1 1 .
:j a :Sub ; :ro 1 ; :sub1 2 .
:k a :Sub ; :ro 1 ; :sub1 2 ; :extra 3 .
"
    );
    let shapes = format!(
        "{PRE}:Root a rdfs:Class, sh:NodeShape ;
  sh:property [ sh:path :ro ] ; sh:closed sh:ByTypes .
:Sub a rdfs:Class, sh:NodeShape ; rdfs:subClassOf :Root ;
  sh:property [ sh:path :sub1 ] ; sh:node :ExtraS .
:ExtraS a sh:NodeShape ; sh:property [ sh:path :extra ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 1, "仅 :i 的 :sub1 越权: {:?}", r.results);
    let v = &r.results[0];
    assert_eq!(v.focus_node, nn("i"));
    assert_eq!(
        v.source_constraint_component,
        sh("ClosedConstraintComponent")
    );
    assert_eq!(v.source_shape, nn("Root"));
    assert_eq!(
        v.value.as_ref(),
        Some(&Term::Literal(Literal {
            lexical: "1".into(),
            datatype: Some(rena_shacl::shape::xsd_nn("integer")),
            lang: None,
            dir: None,
        }))
    );
}

// SHC-130：sh:Debug/sh:Trace severity——结果照常产出且 severity 透传，
// 但不破坏 conforms（spec 默认不允许集 = Violation/Warning/Info；severity-004/005 锚）
#[test]
fn shc130_debug_trace_severity_conforms_true() {
    for (sev, local) in [("sh:Debug", "Debug"), ("sh:Trace", "Trace")] {
        let data = format!("{PRE}:x :p \"not an integer\" .\n");
        let shapes = format!(
            "{PRE}:S a sh:NodeShape ; sh:targetNode :x ;
  sh:property [ sh:path :p ; sh:datatype xsd:integer ; sh:severity {sev} ] .
"
        );
        let r = validate_str(&data, &shapes);
        assert_eq!(r.results.len(), 1, "{local}: 结果照常产出");
        assert_eq!(r.results[0].severity, sh(local), "{local}: severity 透传");
        assert!(r.conforms, "{local}: 不破坏 conforms");
        assert!(!r.has_violation, "{local}: 非 Violation 级");
    }
}

// SHC-131：默认不允许集精确成员——Info/Warning/Violation 破坏 conforms；
// 集外自定义 severity 不破坏（spec shacl12-core 默认集原文；1.1 severity-002 的
// conforms=false 由同结果集内 Info 条目承载，门禁不受影响）
#[test]
fn shc131_default_disallowed_severities() {
    for (sev_term, expect_conforms) in [
        ("sh:Info", false),
        ("sh:Warning", false),
        ("sh:Violation", false),
        (":MySeverity", true),
    ] {
        let data = format!("{PRE}:x :p \"not an integer\" .\n");
        let shapes = format!(
            "{PRE}:S a sh:NodeShape ; sh:targetNode :x ;
  sh:property [ sh:path :p ; sh:datatype xsd:integer ; sh:severity {sev_term} ] .
"
        );
        let r = validate_str(&data, &shapes);
        assert_eq!(r.results.len(), 1);
        assert_eq!(r.conforms, expect_conforms, "{sev_term} conforms 判定");
    }
}

// SHC-132：runner sh:conformanceDisallows 语义——期望报告声明时按其集重算实际
// conforms 再比对（conformance-disallows-001 锚）；未声明维持硬等（-002 锚）
#[test]
fn shc132_conformance_disallows_runner_semantics() {
    let warn_result = ValidationResult {
        focus_node: nn("x"),
        result_path: None,
        value: None,
        source_shape: nn("S"),
        source_constraint_component: sh("DatatypeConstraintComponent"),
        severity: sh("Warning"),
        messages: vec![],
        source_constraint: None,
        detail: vec![],
    };
    let actual = ValidationReport {
        conforms: false, // 引擎默认口径：Warning ∈ 默认不允许集
        results: vec![warn_result],
        truncated: false,
        has_violation: false,
        warnings: vec![],
    };
    // 声明 disallows=[Violation]：Warning 不破 → 有效 conforms=true
    let expected_relaxed = ExpectedReport {
        conforms: true,
        results: vec![],
        conformance_disallows: vec![Term::NamedNode(sh("Violation"))],
    };
    assert!(
        compare_report(&actual, &expected_relaxed).is_ok(),
        "disallows=[Violation] 时 Warning 结果不破坏有效 conforms"
    );
    // 声明 disallows=[Violation] 但期望 false → 有效 true ≠ false → 失配
    let expected_mismatch = ExpectedReport {
        conforms: false,
        results: vec![],
        conformance_disallows: vec![Term::NamedNode(sh("Violation"))],
    };
    assert!(compare_report(&actual, &expected_mismatch).is_err());
    // 未声明：硬等（actual=false vs expected=false → 过；vs true → 失配）
    let expected_default = ExpectedReport {
        conforms: false,
        results: vec![],
        conformance_disallows: vec![],
    };
    assert!(compare_report(&actual, &expected_default).is_ok());
    let expected_default_true = ExpectedReport {
        conforms: true,
        results: vec![],
        conformance_disallows: vec![],
    };
    assert!(compare_report(&actual, &expected_default_true).is_err());
}

// SHC-133：sh:targetWhere——目标 = 数据图中对 where 形状 conforms 的节点
// （targetWhere-001 语义锁：不合条件节点不进目标不验证）
#[test]
fn shc133_target_where_filter() {
    let data = format!(
        "{PRE}:adult a :Person ; :age 18 .
:minor a :Person ; :age 17 .
:voter a :Person ; :age 19 ; :votedFor :adult .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:targetWhere [ sh:class :Person ;
    sh:property [ sh:path :age ; sh:minCount 1 ; sh:minInclusive 18 ] ] ;
  sh:property [ sh:path :votedFor ; sh:minCount 1 ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(
        r.results.len(),
        1,
        "仅 :adult 进目标且违例: {:?}",
        r.results
    );
    assert_eq!(r.results[0].focus_node, nn("adult"));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("MinCountConstraintComponent")
    );
}

// SHC-134：sh:shape 数据图 target——数据图 `x sh:shape S` 三元组把 x 纳入 S 目标
// （shape-001 锚）
#[test]
fn shc134_shape_target_in_data_graph() {
    let data = format!(
        "{PRE}:x rdfs:label \"too many\", \"labels\" ; sh:shape :S .
:y rdfs:label \"one\" ; sh:shape :S .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ;
  sh:property [ sh:path rdfs:label ; sh:maxCount 1 ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].focus_node, nn("x"));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("MaxCountConstraintComponent")
    );
}

// SHC-135：sh:ShapeClass 隐式类 target（targetClassImplicit-002 锚：
// 实例经 subclass 闭包纳入）
#[test]
fn shc135_shape_class_implicit_target() {
    let data = format!(
        "{PRE}:Super a sh:ShapeClass ; sh:in ( :ok ) .
:Sub a rdfs:Class ; rdfs:subClassOf :Super .
:bad a :Sub .
:ok a :Sub .
"
    );
    // ShapeClass 声明内联于数据图（targetClassImplicit-002 同形态）——data/shapes 同图
    let r = validate_str(&data, &data);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert_eq!(r.results[0].focus_node, nn("bad"));
    assert_eq!(r.results[0].source_shape, nn("Super"));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("InConstraintComponent")
    );
}

// SHC-136：sh:expression 约束位（node 形状）——表达式结果不含 true → focus 违例
// （value=focus、sourceConstraint=表达式项；expression-001 锚）；true 常量过
#[test]
fn shc136_expression_constraint_node_shape() {
    let data = format!("{PRE}:x a :T . :y a :T2 .\n");
    let shapes = format!(
        "{PRE}:T a sh:NodeShape, rdfs:Class ; sh:expression false .
:T2 a sh:NodeShape, rdfs:Class ; sh:expression true .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    let v = &r.results[0];
    assert_eq!(v.focus_node, nn("x"));
    assert_eq!(v.value.as_ref(), Some(&nn("x")));
    assert_eq!(
        v.source_constraint_component,
        sh("ExpressionConstraintComponent")
    );
    assert_eq!(
        v.source_constraint.as_ref(),
        Some(&Term::Literal(Literal {
            lexical: "false".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
            lang: None,
            dir: None,
        })),
        "sourceConstraint = 表达式项本身"
    );
}

// SHC-137：sh:expression 约束位（property 形状）——逐值节点以求值（focus=值节点）；
// false 常量 → 每值一违例 value=该值
#[test]
fn shc137_expression_constraint_property_shape() {
    let data = format!("{PRE}:x :p 1, 2 .\n");
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetNode :x ;
  sh:property [ sh:path :p ; sh:expression false ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "两值各一违例: {:?}", r.results);
    assert!(r.results.iter().all(|x| {
        x.focus_node == nn("x")
            && x.source_constraint_component == sh("ExpressionConstraintComponent")
            && x.value.is_some()
    }));
}

// SHC-138：sh:nodeByExpression 约束位——表达式求值结果解释为形状，值节点须 conforms
// （nodeByExpression-001 双文件锚：value=值、sourceConstraint=派生形状）；
// 派生节点非已知形状 → 引擎级 fail-closed Err（不静默按合规放行）
#[test]
fn shc138_node_by_expression_derived_shape() {
    let data = format!(
        "{PRE}:x a :Issue ; :assignedTo :ok, :bad .
:ok a :Person ; :email \"e\" .
:bad a :Person .
"
    );
    let shapes = format!(
        "{PRE}:AssigneeS a sh:NodeShape ;
  sh:property [ sh:path :email ; sh:minCount 1 ] .
:IssueS a sh:NodeShape ; sh:targetClass :Issue ;
  sh:property [ sh:path :assignedTo ; sh:nodeByExpression :AssigneeS ] .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 1, "仅 :bad 不合规: {:?}", r.results);
    let v = &r.results[0];
    assert_eq!(v.focus_node, nn("x"));
    assert_eq!(v.value.as_ref(), Some(&nn("bad")));
    assert_eq!(
        v.source_constraint_component,
        sh("NodeByExpressionConstraintComponent")
    );
    assert_eq!(v.source_constraint.as_ref(), Some(&nn("AssigneeS")));
    // fail-closed：派生形状未定义 → validate Err
    let bad_shapes =
        format!("{PRE}:S a sh:NodeShape ; sh:targetNode :x ; sh:nodeByExpression :NotAShape .\n");
    let outcome = validate_res(&data, &bad_shapes);
    assert!(outcome.is_err(), "派生形状未解析须 Err（fail-closed）");
}

// SHC-139：sh:detail 序列化面——to_quads 产出 sh:detail 链（报告完备性；
// memberShape 违例的内层结果物化）
#[test]
fn shc139_detail_serialized_to_quads() {
    let data = format!("{PRE}:bad rdf:first \"lit\" ; rdf:rest rdf:nil .\n");
    let shapes = format!(
        "{PRE}:IriS a sh:NodeShape ; sh:nodeKind sh:IRI .
:S a sh:NodeShape ; sh:memberShape :IriS ; sh:targetNode :bad .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].detail.len(), 1);
    let quads = r.to_quads();
    assert!(
        quads.iter().any(|q| q.p == sh("detail")),
        "报告 RDF 须物化 sh:detail: {quads:?}"
    );
}

// SHC-140：sh:uniqueValuesFor + sh:targetSubjectsOf——目标枚举形态正交，
// 全局唯一口径不变（uniqueValuesFor-003 锚）
#[test]
fn shc140_unique_values_for_target_subjects_of() {
    let data = format!(
        "{PRE}:a :id \"001\" .
:b :id \"002\" .
:c :id \"DUP\" .
:d :id \"DUP\" .
"
    );
    let shapes = format!(
        "{PRE}:S a sh:NodeShape ; sh:targetSubjectsOf :id ; sh:uniqueValuesFor :id .
"
    );
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "{:?}", r.results);
    assert!(r
        .results
        .iter()
        .all(|x| x.focus_node == nn("c") || x.focus_node == nn("d")));
}

// SHC-141：sh:closed 表外 IRI → MalformedShape fail-closed（仅 sh:ByTypes 收录；
// 布尔 false 维持不产约束的 1.1 口径）
#[test]
fn shc141_closed_unknown_iri_fail_closed() {
    let bad = format!("{PRE}:S a sh:NodeShape ; sh:closed :Nope .\n");
    assert!(
        ShapesGraph::from_quads(&parse_quads(&bad)).is_err(),
        "sh:closed 表外 IRI 须 MalformedShape"
    );
    // 布尔 false 不产约束（1.1 口径不变）
    let off = format!("{PRE}:S a sh:NodeShape ; sh:targetNode :x ; sh:closed false .\n");
    let d = format!("{PRE}:x :anything 1 .\n");
    let r = validate_str(&d, &off);
    assert!(r.results.is_empty() && r.conforms);
}
