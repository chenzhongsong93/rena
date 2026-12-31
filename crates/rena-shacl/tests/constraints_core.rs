//! 约束组件全集求值正反例（批 F T3；SHC-001~004、SHC-019~040 段）

mod common;

use common::validate_str;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_shacl::shape::sh;

const EX: &str = "http://ex.org/";
const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

fn lit_int(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,

        dir: None,
    })
}

fn shapes_with(constraint_line: &str) -> String {
    format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ; {constraint_line} .\n"
    )
}

// 覆盖:测试设计§2.3 SHC-001/002（sh:minCount 反/正）
#[test]
fn shc001_002_min_count() {
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :q 1 .\n"),
        &shapes_with("sh:minCount 1"),
    );
    assert!(!bad.conforms);
    assert_eq!(bad.results.len(), 1);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("MinCountConstraintComponent")
    );
    assert_eq!(bad.results[0].focus_node, nn("A"));
    assert_eq!(bad.results[0].value, None, "minCount 违例无单值");
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &shapes_with("sh:minCount 1"),
    );
    assert!(ok.conforms);
}

// 覆盖:测试设计§2.3 SHC-003/004（sh:maxCount 反/正）
#[test]
fn shc003_004_max_count() {
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 , 2 , 3 .\n"),
        &shapes_with("sh:maxCount 2"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("MaxCountConstraintComponent")
    );
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 , 2 .\n"),
        &shapes_with("sh:maxCount 2"),
    );
    assert!(ok.conforms);
}

// 覆盖:测试设计§2.3 SHC-019/020（sh:minInclusive 反/正；整数 i128 精确比较）
#[test]
fn shc019_020_min_inclusive() {
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 3 .\n"),
        &shapes_with("sh:minInclusive 4"),
    );
    assert!(!bad.conforms);
    assert_eq!(bad.results[0].value, Some(lit_int(3)));
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("MinInclusiveConstraintComponent")
    );
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 4 .\n"),
        &shapes_with("sh:minInclusive 4"),
    );
    assert!(ok.conforms, "等于边界满足 Inclusive");
}

// 覆盖:测试设计§2.3 SHC-021/022（sh:maxExclusive 反/正；
// C2：ill-typed 值 → 违例，spec §4.3.1，minInclusive-002 期望全违例背书）
#[test]
fn shc021_022_max_exclusive() {
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 4 .\n"),
        &shapes_with("sh:maxExclusive 4"),
    );
    assert!(!bad.conforms, "等于边界违反 Exclusive");
    // C2 反转：\"abc\"^^xsd:integer 词法不可解析 → 不可比较 → 该值产违例
    // （minInclusive-002/003、lessThan-002 期望全违例背书；旧「跳过记 INFO」口径废止）
    let ill = validate_str(
        &format!("@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n:A :p \"abc\"^^xsd:integer .\n"),
        &shapes_with("sh:maxExclusive 4"),
    );
    assert!(!ill.conforms, "ill-typed 值 → 违例（C2，spec §4.3.1）");
    assert_eq!(ill.results.len(), 1, "该 ill-typed 值一条违例");
    assert_eq!(
        ill.results[0].source_constraint_component,
        sh("MaxExclusiveConstraintComponent")
    );
    assert!(
        matches!(&ill.results[0].value, Some(Term::Literal(l)) if l.lexical == "abc"),
        "value = 该 ill-typed 值节点"
    );
}

// 覆盖:测试设计§2.3 SHC-023~026（sh:minLength/maxLength 正反）
#[test]
fn shc023_026_string_length() {
    let bad_min = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"ab\" .\n"),
        &shapes_with("sh:minLength 3"),
    );
    assert!(!bad_min.conforms);
    assert_eq!(
        bad_min.results[0].source_constraint_component,
        sh("MinLengthConstraintComponent")
    );
    let bad_max = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"abcd\" .\n"),
        &shapes_with("sh:maxLength 3"),
    );
    assert!(!bad_max.conforms);
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"abc\" .\n"),
        &shapes_with("sh:minLength 3 ; sh:maxLength 3"),
    );
    assert!(ok.conforms);
}

// 覆盖:测试设计§2.3 SHC-027（sh:pattern + sh:flags "i"，pattern-002 语义库级锁：搜索非锚定）
#[test]
fn shc027_pattern_with_flags() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"aLdI\" .\n"),
        &shapes_with("sh:pattern \"Aldi\" ; sh:flags \"i\""),
    );
    assert!(ok.conforms, "flags i 大小写不敏感（pattern-002 实证）");
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"Alti\" .\n"),
        &shapes_with("sh:pattern \"Aldi\" ; sh:flags \"i\""),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("PatternConstraintComponent")
    );
    // 搜索语义（非全串锚定）：子串命中即合规
    let substr = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"xxAldixx\" .\n"),
        &shapes_with("sh:pattern \"Aldi\""),
    );
    assert!(substr.conforms, "fn:matches 搜索语义：子串命中");
}

// 覆盖:测试设计§2.3 SHC-028（sh:languageIn，langMatches 基本区间语义，ADR-F4）
#[test]
fn shc028_language_in() {
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"hello\"@en-US .\n"),
        &shapes_with("sh:languageIn ( \"en\" \"de\" )"),
    );
    assert!(ok.conforms, "\"en\" 命中 \"en-US\"（langMatches 基本区间）");
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"bonjour\"@fr .\n"),
        &shapes_with("sh:languageIn ( \"en\" \"de\" )"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("LanguageInConstraintComponent")
    );
    let no_lang = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"plain\" .\n"),
        &shapes_with("sh:languageIn ( \"en\" )"),
    );
    assert!(!no_lang.conforms, "无语言标签违例");
}

// 覆盖:测试设计§2.3 SHC-029/030（sh:uniqueLang 反/正）
#[test]
fn shc029_030_unique_lang() {
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"a\"@en , \"b\"@en .\n"),
        &shapes_with("sh:uniqueLang true"),
    );
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("UniqueLangConstraintComponent")
    );
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p \"a\"@en , \"b\"@de , \"c\" .\n"),
        &shapes_with("sh:uniqueLang true"),
    );
    assert!(ok.conforms, "无语言标签值不参与 uniqueLang");
}

// 覆盖:测试设计§2.3 SHC-031/032（qualifiedValueShape + qualifiedMin/MaxCount 独立计数）
#[test]
fn shc031_032_qualified_min_max_count() {
    // 3 个值中 2 个符合 :Q（a :C）→ min 2 合规、max 1 违例
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ;\n\
         \x20 sh:qualifiedValueShape :Q ; sh:qualifiedMinCount 2 ; sh:qualifiedMaxCount 2 .\n\
         :Q sh:class :C .\n"
    );
    let data = format!("@prefix : <{EX}> .\n:A :p :v1 , :v2 , :v3 .\n:v1 a :C .\n:v2 a :C .\n");
    let ok = validate_str(&data, &shapes);
    assert!(ok.conforms, "qualified 计数 2 ∈ [2,2] 合规");
    let bad_max = validate_str(
        &data,
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ;\n\
             \x20 sh:qualifiedValueShape :Q ; sh:qualifiedMaxCount 1 .\n\
             :Q sh:class :C .\n"
        ),
    );
    assert!(!bad_max.conforms);
    assert_eq!(
        bad_max.results[0].source_constraint_component,
        sh("QualifiedMaxCountConstraintComponent")
    );
    let bad_min = validate_str(
        &data,
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:path :p ;\n\
             \x20 sh:qualifiedValueShape :Q ; sh:qualifiedMinCount 3 .\n\
             :Q sh:class :C .\n"
        ),
    );
    assert_eq!(
        bad_min.results[0].source_constraint_component,
        sh("QualifiedMinCountConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-033（qualifiedValueShapesDisjoint：双命中的值对各方均不计数）
#[test]
fn shc033_qualified_disjoint_counting() {
    // :v 同时符合 :Q1 与 :Q2 → disjoint 下对 :P1/:P2 均不计数 → 两侧 min 1 均违例
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ;\n\
         \x20 sh:property :P1 ; sh:property :P2 .\n\
         :P1 sh:path :p ; sh:qualifiedValueShape :Q1 ; sh:qualifiedMinCount 1 ; sh:qualifiedValueShapesDisjoint true .\n\
         :P2 sh:path :p ; sh:qualifiedValueShape :Q2 ; sh:qualifiedMinCount 1 ; sh:qualifiedValueShapesDisjoint true .\n\
         :Q1 sh:class :C1 .\n:Q2 sh:class :C2 .\n"
    );
    let data = format!("@prefix : <{EX}> .\n:A :p :v .\n:v a :C1 , :C2 .\n");
    let r = validate_str(&data, &shapes);
    assert_eq!(r.results.len(), 2, "双命中值两侧均不计数 → 两条 min 违例");
    assert!(r
        .results
        .iter()
        .all(|x| x.source_constraint_component == sh("QualifiedMinCountConstraintComponent")));
}

// 覆盖:测试设计§2.3 SHC-034（sh:xone 恰一；重复成员不去重，xone-duplicate 实证）
#[test]
fn shc034_xone_and_duplicate() {
    let shapes = |xone_list: &str| {
        format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:xone ( {xone_list} ) .\n\
             :Q1 sh:class :C1 .\n:Q2 sh:class :C2 .\n"
        )
    };
    let data = format!("@prefix : <{EX}> .\n:A a :C1 .\n");
    let ok = validate_str(&data, &shapes(":Q1 :Q2"));
    assert!(ok.conforms, "恰一个成员符合");
    let both = validate_str(
        &format!("@prefix : <{EX}> .\n:A a :C1 , :C2 .\n"),
        &shapes(":Q1 :Q2"),
    );
    assert!(!both.conforms, "两个成员符合 → 违例");
    let dup = validate_str(&data, &shapes(":Q1 :Q1"));
    assert!(
        !dup.conforms,
        "重复成员符合两次计数 2 → 违例（xone-duplicate 实证）"
    );
    assert_eq!(
        dup.results[0].source_constraint_component,
        sh("XoneConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-035（sh:node 递归：违例归父形状，嵌套违例不进报告，node-001 锁）
#[test]
fn shc035_node_nested_violation_fields() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:node :N .\n\
             :N sh:class :C .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1, "嵌套形状违例不进报告（node-001 实证）");
    let v = &r.results[0];
    assert_eq!(v.source_constraint_component, sh("NodeConstraintComponent"));
    assert_eq!(v.source_shape, nn("S"), "sourceShape = 父形状");
    assert_eq!(v.focus_node, nn("A"));
    assert_eq!(
        v.value,
        Some(nn("A")),
        "value = 不符合的 value node（node shape 即 focus）"
    );
    let ok = validate_str(
        &format!("@prefix : <{EX}> .\n:A a :C .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:node :N .\n\
             :N sh:class :C .\n"
        ),
    );
    assert!(ok.conforms);
}

// 覆盖:测试设计§2.3 SHC-036（sh:property 结构化递归：嵌套违例原样进报告，property-001 锁）
#[test]
fn shc036_property_nested_violation_fields() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:P1 a :Person ; :addr :A1 .\n:A1 :city :C1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :Person ;\n\
             \x20 sh:property [ sh:path :addr ; sh:property :PS2 ] .\n\
             :PS2 sh:path :city ; sh:class :City .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1);
    let v = &r.results[0];
    assert_eq!(
        v.focus_node,
        nn("A1"),
        "focus = 嵌套 property shape 的 focus"
    );
    assert_eq!(
        v.source_shape,
        nn("PS2"),
        "sourceShape = 嵌套形状（property-001 实证）"
    );
    assert_eq!(
        v.source_constraint_component,
        sh("ClassConstraintComponent")
    );
    assert_eq!(v.value, Some(nn("C1")));
}

// 覆盖:测试设计§2.3 SHC-037（sh:and 全符合）
#[test]
fn shc037_and() {
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:and ( :Q1 :Q2 ) .\n\
         :Q1 sh:class :C1 .\n:Q2 sh:class :C2 .\n"
    );
    let ok = validate_str(&format!("@prefix : <{EX}> .\n:A a :C1 , :C2 .\n"), &shapes);
    assert!(ok.conforms);
    let bad = validate_str(&format!("@prefix : <{EX}> .\n:A a :C1 .\n"), &shapes);
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("AndConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-038（sh:or 至少一符合）
#[test]
fn shc038_or() {
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:or ( :Q1 :Q2 ) .\n\
         :Q1 sh:class :C1 .\n:Q2 sh:class :C2 .\n"
    );
    let ok = validate_str(&format!("@prefix : <{EX}> .\n:A a :C2 .\n"), &shapes);
    assert!(ok.conforms);
    let bad = validate_str(&format!("@prefix : <{EX}> .\n:A a :C3 .\n"), &shapes);
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("OrConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-039（sh:not 须不符合）
#[test]
fn shc039_not() {
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:not :Q1 .\n\
         :Q1 sh:class :C1 .\n"
    );
    let ok = validate_str(&format!("@prefix : <{EX}> .\n:A a :C2 .\n"), &shapes);
    assert!(ok.conforms);
    assert!(ok.conforms);
    let bad = validate_str(&format!("@prefix : <{EX}> .\n:A a :C1 .\n"), &shapes);
    assert!(!bad.conforms);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("NotConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-040（sh:closed + ignoredProperties；允许谓语 = property paths ∪ ignored）
#[test]
fn shc040_closed_with_ignored() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 ; :extra 2 ; :keep 3 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:closed true ;\n\
             \x20 sh:ignoredProperties ( :keep ) ; sh:property [ sh:path :p ] .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1, ":p 允许、:keep ignored、仅 :extra 违例");
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("ClosedConstraintComponent")
    );
    assert_eq!(r.results[0].value, Some(lit_int(2)));
    // closed-001/002/personexample 实证：违例须带 sh:resultPath = 违例谓语（I2）
    assert_eq!(
        r.results[0].result_path,
        Some(rena_shacl::shape::property_shape::PathExpr::Predicate(
            NamedNode::new(format!("{EX}extra"))
        ))
    );
}

// 覆盖:详设§3.3.10——循环 sh:node 引用 visited (focus, shape) 防环不栈溢出
#[test]
fn engine_recursion_cycle_terminates() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:X :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:A a sh:NodeShape ; sh:targetNode :X ; sh:node :B .\n\
             :B a sh:NodeShape ; sh:node :A .\n"
        ),
    );
    assert!(
        r.conforms,
        "spec §3.4.3 未定义递归形状语义，本实现选择非递归语义（按 conforms 处理，M1）"
    );
}

// 覆盖:批 F T5 bug 修复回归（maxLength bnode 违例）
// bnode 值节点参与 sh:maxLength 求值：bnode 无词法形式按 spec §4.2.3 视为违例
// （node/maxLength-001 期望 _:b34236 产 MaxLength 违例背书）。
#[test]
fn shc_max_length_bnode_value_violates() {
    let bad = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p [ :q 1 ] .\n"),
        &shapes_with("sh:maxLength 4"),
    );
    assert!(!bad.conforms, "bnode 值违反 sh:maxLength");
    assert_eq!(bad.results.len(), 1);
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("MaxLengthConstraintComponent")
    );
    assert!(
        matches!(bad.results[0].value, Some(Term::BlankNode(_))),
        "value = 该 bnode 值节点"
    );
}

// 覆盖:批 F T5 bug 修复回归（uniqueLang 布尔词法严格判定）
// sh:uniqueLang 仅 "true"^^xsd:boolean 激活；"1"^^xsd:boolean 不激活、约束被忽略
// （property/uniqueLang-002 背书：spec 仅提 true，"1" 视为 false）。
#[test]
fn shc_unique_lang_boolean_lexical_strict() {
    let data = format!("@prefix : <{EX}> .\n:A :p \"HI\"@en , \"Hi\"@en .\n");
    // "1"^^xsd:boolean：不激活，重复 lang 也不违例
    let ignored = validate_str(&data, &shapes_with("sh:uniqueLang \"1\"^^xsd:boolean"));
    assert!(
        ignored.conforms,
        "\"1\"^^xsd:boolean 不激活 uniqueLang（uniqueLang-002）"
    );
    // 对照："true"^^xsd:boolean 激活，重复 @en 违例
    let active = validate_str(&data, &shapes_with("sh:uniqueLang \"true\"^^xsd:boolean"));
    assert!(!active.conforms, "\"true\"^^xsd:boolean 激活 uniqueLang");
    assert_eq!(
        active.results[0].source_constraint_component,
        sh("UniqueLangConstraintComponent")
    );
}

// 覆盖:测试设计§2.3 SHC-158（批 R T6-B1，Debt #15⑤ 清偿：pattern 编译 EvalCx
// 缓存——同 shape 多 focus 共享一次编译，缓存不串扰行为等价锚：合法/违例混合
// focus 结果逐一定位 + flags 不同 key 分离不误复用）
#[test]
fn shc158_pattern_compile_cache_behavior_parity() {
    // 三 focus 共享同 shape（多 targetNode）：两合法一违例——缓存复用下
    // 逐 focus 结果不错位
    let r = validate_str(
        &format!("@prefix : <{EX}> .
:A :p \"Aldi\" .
:B :p \"aLdI\" .
:C :p \"Alti\" .
"),
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A, :B, :C ; sh:path :p ; sh:pattern \"Aldi\" ; sh:flags \"i\" .
"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1, "{:?}", r.results);
    assert!(
        matches!(&r.results[0].focus_node, Term::NamedNode(n) if n.0 == format!("{EX}C")),
        "违例须定位 C（缓存不吞不错位）: {:?}",
        r.results
    );
    // flags 分键锚：无 flags（大小写敏感）同 pattern 不复用 i 缓存——"aLdI" 应违例
    let r2 = validate_str(
        &format!(
            "@prefix : <{EX}> .
:A :p \"aLdI\" .
"
        ),
        &shapes_with("sh:pattern \"Aldi\""),
    );
    assert!(!r2.conforms, "无 i flags 时 aLdI 不匹配（大小写敏感分键）");
}

// 覆盖:测试设计§2.3 SHC-159（批 R T6-B2，Debt #15④ 清偿：dateTime 词法非法
// 判 ill-typed——datatype 约束面与 range 侧归一；合法词法零退化锚）
#[test]
fn shc159_datetime_lexical_ill_typed() {
    let bad = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"2024-13-45T99:99:99\"^^xsd:dateTime .
"
        ),
        &shapes_with("sh:datatype xsd:dateTime"),
    );
    assert!(!bad.conforms, "词法非法 dateTime → ill-typed 违例");
    assert_eq!(
        bad.results[0].source_constraint_component,
        sh("DatatypeConstraintComponent")
    );
    // 合法词法零退化（无 tz 亦合法词法——tz 语义属比较面不归本面）
    let ok = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"2024-01-15T10:30:00\"^^xsd:dateTime .
"
        ),
        &shapes_with("sh:datatype xsd:dateTime"),
    );
    assert!(ok.conforms, "合法词法（含无 tz）不违例: {:?}", ok.results);
}

// 覆盖:测试设计§2.3 SHC-160（批 R T6-B3，Debt #15③ 清偿：>i128 整数 BigInt
// 精确比较——旧 f64 回落失真面关闭；datatype 约束面不误判 ill-typed 双锚）
#[test]
fn shc160_bigint_beyond_i128_precise() {
    // 2^127 = 170141183460469231731687303715884105728（超 i128::MAX 1）
    // minInclusive 2^127：值恰等 → conforms（f64 旧路径亦过——差异在减一面）；
    // minExclusive 同值 → 违例（f64 精度下等值比较亦违例……本锚钉精确语义本身）
    let big = "170141183460469231731687303715884105728"; // 2^127
    let r = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"{big}\"^^xsd:integer .
"
        ),
        &shapes_with(&format!("sh:minInclusive \"{big}\"^^xsd:integer")),
    );
    assert!(r.conforms, "2^127 >= 2^127 精确等值: {:?}", r.results);
    // datatype 面：合法大整数不判 ill-typed（旧 i128 parse 失败误判面关闭）
    let r2 = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"{big}\"^^xsd:integer .
"
        ),
        &shapes_with("sh:datatype xsd:integer"),
    );
    assert!(
        r2.conforms,
        "超 i128 合法 integer 非 ill-typed: {:?}",
        r2.results
    );
    // 大数比较严格序：2^127 vs 2^127+1 minInclusive → conforms（f64 同值失真面：
    // 旧路径 2^127+1 与 2^127 同判等——精确面必须区分；反向 minInclusive 2^127+1
    // 值 2^127 须违例）
    let big1 = "170141183460469231731687303715884105729"; // 2^127+1
    let r3 = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"{big}\"^^xsd:integer .
"
        ),
        &shapes_with(&format!("sh:minInclusive \"{big1}\"^^xsd:integer")),
    );
    assert!(!r3.conforms, "2^127 < 2^127+1 精确判定: {:?}", r3.results);
}

// 覆盖:测试设计§2.3 SHC-161（批 R T6-B3：decimal 精确定点——f64 失真面实证：
// 1.0000000000000000001 在 f64 = 1.0，minExclusive "1.0" 精确面应 conforms）
#[test]
fn shc161_decimal_fixed_point_precise() {
    let r = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"1.0000000000000000001\"^^xsd:decimal .
"
        ),
        &shapes_with("sh:minExclusive \"1.0\"^^xsd:decimal"),
    );
    assert!(
        r.conforms,
        "1.0000000000000000001 > 1.0 精确定点（f64 同值失真面关闭）: {:?}",
        r.results
    );
    // 值等面：1.10 = 1.1（尾零书写形态不扰值等）
    let r2 = validate_str(
        &format!(
            "@prefix : <{EX}> .
{SH_PRE}:A :p \"1.10\"^^xsd:decimal .
"
        ),
        &shapes_with("sh:minInclusive \"1.1\"^^xsd:decimal ; sh:maxInclusive \"1.1\"^^xsd:decimal"),
    );
    assert!(r2.conforms, "1.10 值等 1.1: {:?}", r2.results);
}
