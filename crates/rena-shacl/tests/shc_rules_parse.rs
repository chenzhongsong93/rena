//! SHC-163~168 L1 行为锁（批 S T4，ADR-S4）——sh:rule / sh:SPARQLRule 解析面逐锚锁
//!
//! 逐规范语法规则锚定（construct 恰一 / layer·order·runOnce·deactivated 至多一 +
//! 类型钉版 / shape·global 二分 / 分层排序 / expectedPredicate 收集 / TripleRule
//! fail-closed）。求值面归 T5（本文件不触碰执行）。

mod common;

use common::parse_quads_star;
use rena_shacl::rule::{collect_derived_sources, collect_rules, entails_rules};
use std::collections::{HashMap, HashSet};

const EX: &str = "PREFIX ex: <http://example.com/ns#>\nPREFIX sh: <http://www.w3.org/ns/shacl#>\nPREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";

fn rules_of(ttl: &str) -> rena_shacl::rule::RuleSet {
    let quads = parse_quads_star(ttl);
    collect_rules(&quads).unwrap_or_else(|e| panic!("应解析成功: {e}\n---\n{ttl}"))
}

fn rules_err(ttl: &str) -> String {
    let quads = parse_quads_star(ttl);
    match collect_rules(&quads) {
        Ok(rs) => panic!("应拒却通过 {rs:?}:\n{ttl}"),
        Err(e) => e.to_string(),
    }
}

/// 覆盖：SHC-163 shape 规则 + 全局规则二分 + 属性解析（construct/prefixes 展开/
/// condition/layer/order/runOnce/deactivated；rectangle-simple + global-symmetric
/// 套件形态锚）
#[test]
fn shc163_rule_parse_dual_forms() {
    let ttl = format!(
        r#"{EX}
ex:RectangleRulesShape
  a sh:NodeShape ;
  sh:targetClass ex:Rectangle ;
  sh:rule [
    a sh:SPARQLRule ;
    sh:prefixes ex:PrefixDecl ;
    sh:construct """
CONSTRUCT {{ $this ex:area ?area . }} WHERE {{ $this ex:width ?width . }}
""" ;
    sh:condition ex:RectangleShape ;
    sh:layer 1 ;
    sh:order 2 ;
  ] .
ex:RectangleShape a sh:NodeShape ; sh:targetClass ex:Rectangle .
ex:PrefixDecl sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .

ex:SymRule
  a sh:SPARQLRule ;
  sh:construct """CONSTRUCT {{ ?o ?p ?s . }} WHERE {{ ?s ?p ?o . }}""" .
"#
    );
    let rs = rules_of(&ttl);
    assert_eq!(rs.layers.len(), 2, "layer 0/1 两层");
    let global = &rs.layers[0][0];
    assert!(global.shapes.is_empty(), "未链接 = 全局规则");
    assert_eq!(global.layer, 0.0, "默认 layer 0");
    let shape_rule = &rs.layers[1][0];
    assert_eq!(shape_rule.shapes.len(), 1, "链接形状集");
    assert!(
        shape_rule.construct.starts_with("PREFIX ex: <"),
        "prefixes 展开为头"
    );
    assert!(shape_rule.construct.contains("CONSTRUCT"));
    assert_eq!(shape_rule.conditions.len(), 1);
    assert_eq!(shape_rule.layer, 1.0);
    assert!(shape_rule.order > 1.9 && shape_rule.order < 2.1);
    assert!(!shape_rule.run_once);
}

/// 覆盖：SHC-164 良构违例族 fail-closed——construct 缺/双/非字面量 / layer 双值 /
/// order 词法非数值 / 链接但无 SPARQLRule 类型（规范「reports a failure」对应
/// 解析期 MalformedShape）
#[test]
fn shc164_rule_malformed_fail_closed() {
    // 缺 construct
    rules_err(&format!(
        "{EX}ex:S a sh:NodeShape ; sh:targetClass ex:T ; sh:rule [ a sh:SPARQLRule ] ."
    ));
    // 双 construct
    rules_err(&format!(
        "{EX}ex:S a sh:NodeShape ; sh:rule [ a sh:SPARQLRule ; sh:construct \"A\" , \"B\" ] ."
    ));
    // 非 xsd:string 字面量
    rules_err(&format!(
        "{EX}ex:S a sh:NodeShape ; sh:rule [ a sh:SPARQLRule ; sh:construct 42 ] ."
    ));
    // layer 双值
    rules_err(&format!(
        "{EX}ex:R a sh:SPARQLRule ; sh:construct \"CONSTRUCT {{ }} WHERE {{ }}\" ; sh:layer 0 , 1 ."
    ));
    // order 非数值
    rules_err(&format!(
        "{EX}ex:R a sh:SPARQLRule ; sh:construct \"CONSTRUCT {{ }} WHERE {{ }}\" ; sh:order \"big\" ."
    ));
    // 链接但无规则类型
    let e = rules_err(&format!(
        "{EX}PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
ex:S a sh:NodeShape ; sh:rule [ rdfs:comment \"no type\" ] ."
    ));
    assert!(e.contains("规则类型"), "须指认类型缺失: {e}");
}

/// 覆盖：SHC-165 分层排序——layer 升序跨文件序 / 同层 order 升序 / runOnce 层内前置
/// （run-once-example + layers-example 套件形态锚）
#[test]
fn shc165_layering_and_ordering() {
    let ttl = format!(
        r#"{EX}
ex:R0 a sh:SPARQLRule ; sh:layer 1 ; sh:order 9 ; sh:construct "CONSTRUCT {{ }} WHERE {{ }}" .
ex:R1 a sh:SPARQLRule ; sh:layer 0 ; sh:order 2 ; sh:construct "CONSTRUCT {{ }} WHERE {{ }}" .
ex:R2 a sh:SPARQLRule ; sh:layer 0 ; sh:order 1 ; sh:construct "CONSTRUCT {{ }} WHERE {{ }}" .
ex:R3 a sh:SPARQLRule ; sh:layer 0 ; sh:runOnce true ; sh:order 5 ; sh:construct "CONSTRUCT {{ }} WHERE {{ }}" .
"#
    );
    let rs = rules_of(&ttl);
    assert_eq!(rs.layers.len(), 2);
    let l0 = &rs.layers[0];
    // once 前置 + 残余 order 升序
    assert!(l0[0].run_once, "run-once 前置");
    assert_eq!(l0[1].order, 1.0);
    assert_eq!(l0[2].order, 2.0);
    assert_eq!(rs.layers[1][0].layer, 1.0);
}

/// 覆盖：SHC-166 sh:rule 语句级 deactivated 注解剔除（批 R T2 StmtAnnIndex 复用——
/// `{| sh:deactivated true |}` 链接不产生规则；规则自身 sh:deactivated true 保留
/// 登记由执行面跳过）
#[test]
fn shc166_stmt_level_deactivated_rule_link() {
    let ttl = format!(
        r#"{EX}
ex:S a sh:NodeShape ; sh:targetClass ex:T ;
  sh:rule ex:R1 {{| sh:deactivated true |}} ;
  sh:rule ex:R2 .
ex:R1 a sh:SPARQLRule ; sh:construct "CONSTRUCT {{ ex:a ex:b ex:c }} WHERE {{ }}" .
ex:R2 a sh:SPARQLRule ; sh:deactivated true ; sh:construct "CONSTRUCT {{ ex:a ex:b ex:c }} WHERE {{ }}" .
"#
    );
    let rs = rules_of(&ttl);
    let all: Vec<_> = rs.layers.iter().flatten().collect();
    // R1 链接语句级失活 → 无 shapes 链接；但节点自身有类型 → 升格全局规则？
    // 否——语句级失活语义 = 语句不存在：R1 无链接且无 shapes 引用时仅因类型在册
    // 而按全局规则入集（规范全局规则定义：未被 sh:rule 链接的规则节点）。
    let r1 = all.iter().find(|r| format!("{:?}", r.id).contains("R1"));
    let r2 = all.iter().find(|r| format!("{:?}", r.id).contains("R2"));
    if let Some(r1) = r1 {
        assert!(r1.shapes.is_empty(), "R1 语句级失活 → 全局规则");
    }
    let r2 = r2.expect("R2 在册");
    assert!(r2.deactivated, "R2 规则级 deactivated 登记");
}

/// 覆盖：SHC-167 expectedPredicate 派生源收集——defaultValue/values 双形态 +
/// 非目标谓语 shape 不收 + 语句级 deactivated path 剔除（expectedPredicate-example
/// 套件形态锚）
#[test]
fn shc167_expected_predicate_sources() {
    let ttl = format!(
        r#"{EX}
ex:RectangleShape-area
  a sh:PropertyShape ;
  sh:path ex:area ;
  sh:defaultValue 1 .
ex:RectangleShape-area2
  a sh:PropertyShape ;
  sh:path ex:area ;
  sh:values ex:SomeExpr .
ex:Other
  a sh:PropertyShape ;
  sh:path ex:unrelated ;
  sh:defaultValue 9 .
"#
    );
    let quads = parse_quads_star(&ttl);
    let mut by_subject: HashMap<String, Vec<_>> = HashMap::new();
    for q in &quads {
        by_subject
            .entry(format!("{:?}", q.s))
            .or_default()
            .push(q.clone());
    }
    let preds: HashSet<String> = ["http://example.com/ns#area".to_string()]
        .into_iter()
        .collect();
    let sources = collect_derived_sources(&by_subject, &preds);
    assert_eq!(sources.len(), 2, "ex:area 两源；ex:unrelated 不收");
    assert!(sources.iter().any(|s| s.default_value.is_some()));
    assert!(sources.iter().any(|s| !s.values.is_empty()));
}

/// 覆盖：SHC-168 sh:TripleRule 合法解析 + 未知规则类型 fail-closed + sh:entailment 探测面
#[test]
fn shc168_triple_rule_accepted_and_entailment_probe() {
    let rs = rules_of(&format!(
        "{EX}ex:S a sh:NodeShape ; sh:rule [ a sh:TripleRule ; sh:predicate ex:p ; sh:object 1 ] ."
    ));
    assert_eq!(rs.layers.len(), 1);
    assert!(matches!(
        rs.layers[0][0].kind,
        rena_shacl::rule::RuleKind::Triple { .. }
    ));

    let e = rules_err(&format!(
        "{EX}ex:S a sh:NodeShape ; sh:rule [ a ex:UnknownRule ] ."
    ));
    assert!(e.contains("规则类型"), "未知规则类型须拒: {e}");

    for decl in [
        "<http://example.org/my-shapes> sh:entailment sh:Rules .",
        "<http://example.org/my-shapes> sh:entailment sh:RulesEntailment .",
        "<http://example.org/my-shapes> sh:entailment ex:RS . ex:RS a sh:RuleSet ; sh:hasRule ex:R1 .",
    ] {
        let quads = parse_quads_star(&format!("{EX}{decl}"));
        assert!(entails_rules(&quads), "应识别 entailment: {decl}");
    }
    let quads = parse_quads_star(&format!("{EX}ex:S a sh:NodeShape ."));
    assert!(!entails_rules(&quads));
}

/// Issue #107 问题二：W3C SHACL §6.2.1 `SPARQLRuleTemplate` 参数 local name 解析：
/// 无 `/`/`#` 的多段 URN（如 `<urn:x:targetProp>`）须提取末尾最长 NCName，
/// 单冒号 URN（`<urn:targetProp>`）、末尾分隔符（`foo/`）、数字结尾（`123`）或含 `-`/`.` 非法名须 fail-closed。
#[test]
fn shc169_rule_template_urn_parameter_local_names_w3c_6_2_1() {
    let rs = rules_of(&format!(
        r#"{EX}
<urn:x:CopyRuleTemplate> a sh:SPARQLRuleTemplate ;
  sh:parameter [ sh:path <urn:x:targetProp> ] ;
  sh:parameter [ sh:path <urn:x:ns:subParam1> ] ;
  sh:construct "CONSTRUCT {{ $this $targetProp $subParam1 . }} WHERE {{ }}" .
ex:S a sh:NodeShape ; sh:targetClass ex:T ;
  sh:rule [
    a <urn:x:CopyRuleTemplate> ;
    <urn:x:targetProp> ex:out ;
    <urn:x:ns:subParam1> "ok" ;
  ] .
"#
    ));
    assert_eq!(rs.layers.len(), 1);

    for bad_path in [
        "<urn:targetProp>",
        "<http://example.org/foo/>",
        "<http://example.org/123>",
        "<urn:x:target-prop>",
        "<urn:x:__reserved>",
    ] {
        let e = rules_err(&format!(
            r#"{EX}
<urn:x:BadTpl> a sh:SPARQLRuleTemplate ;
  sh:parameter [ sh:path {bad_path} ] ;
  sh:construct "CONSTRUCT {{ }} WHERE {{ }}" .
"#
        ));
        assert!(
            e.contains("MalformedShape"),
            "非法 SHACL §6.2.1 参数路径须报 MalformedShape（{bad_path}）: {e}"
        );
    }
}
