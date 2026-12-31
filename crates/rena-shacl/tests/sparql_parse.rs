//! 批 N T2：SHACL-SPARQL 解析面锁（SHC-061~065，Debt #14，P1-N T2）
//!
//! 红绿证据：红步（2026-08-14，base e271bb4）——现状 sh:sparql/组件声明走
//! 「未知谓语忽略 + WARN」（shape/mod.rs:394 臂），Constraint 无 SPARQL 变体
//! → 本文件五锁全 FAIL（解析产物缺失）。
//!
//! 覆盖:测试设计§2.3 SHC-061（sh:sparql 解析 + PREFIX 展开 + message 直通）/
//!      SHC-062（sh:prefixes owl:imports 传递遍历）/ SHC-063（自定义组件声明
//!      subClassOf 闭包识别）/ SHC-064（形状组件参数调用 + optional/必需缺席语义）/
//!      SHC-065（validator 三形态 select/ask + node/property 作用域）

use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
use rena_rdf::term::{Quad, Term};
use rena_shacl::constraint::Constraint;
use rena_shacl::shape::ShapesGraph;

fn parse_sg(ttl: &str) -> ShapesGraph {
    let quads: Vec<Quad> = TurtleParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    ShapesGraph::from_quads(&quads).unwrap()
}

fn shape_by_iri(sg: &ShapesGraph, iri: &str) -> rena_shacl::shape::Shape {
    sg.shapes()
        .iter()
        .find(|s| matches!(&s.id, Term::NamedNode(n) if n.0 == iri))
        .unwrap_or_else(|| panic!("形状 {iri} 未解析"))
        .clone()
}

// 覆盖:测试设计§2.3 SHC-061（sh:sparql 引用形态解析：PREFIX 展开 + message 直通）
#[test]
fn shc_n_sparql_constraint_parse() {
    let sg = parse_sg(
        r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:Doc sh:declare [ sh:prefix "rdfs" ; sh:namespace "http://www.w3.org/2000/01/rdf-schema#" ] .
ex:S a sh:NodeShape ; sh:targetNode ex:x ;
    sh:sparql ex:C .
ex:C sh:message "no label" ; sh:prefixes ex:Doc ;
    sh:select "SELECT $this ?value WHERE { $this rdfs:label ?value }" .
"#,
    );
    let s = shape_by_iri(&sg, "http://e/S");
    let c = s
        .constraints
        .iter()
        .find(|c| matches!(c, Constraint::SparqlSelect { .. }))
        .expect("sh:sparql 应解析为 SparqlSelect 约束（现状忽略=红步证据）");
    let Constraint::SparqlSelect {
        node,
        query,
        messages,
        severity: _,
    } = c
    else {
        unreachable!()
    };
    assert!(
        query.contains("PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>"),
        "sh:prefixes 应展开为 PREFIX 头，实际 {query}"
    );
    assert!(query.contains("SELECT $this"), "查询文本保留");
    assert_eq!(messages.len(), 1, "message 直通");
    assert!(
        matches!(node, Term::NamedNode(n) if n.0 == "http://e/C"),
        "sourceConstraint 节点 IRI"
    );
}

// 覆盖:测试设计§2.3 SHC-062（sh:prefixes 目标经 owl:imports 传递收集 sh:declare）
#[test]
fn shc_n_prefixes_owl_imports_traversal() {
    // prefixes-001 同构：约束 sh:prefixes → ex:TestPrefixes（decl test: + owl:imports
    // 文档根）；文档根（decl ex:）——两前缀都须进 PREFIX 头
    let sg = parse_sg(
        r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
ex:Doc sh:declare [ sh:prefix "ex" ; sh:namespace "http://e/" ] .
ex:TestPrefixes owl:imports ex:Doc ;
    sh:declare [ sh:prefix "test" ; sh:namespace "http://test/" ] .
ex:S a sh:NodeShape ; sh:targetNode ex:x ;
    sh:sparql [ sh:prefixes ex:TestPrefixes ;
        sh:select "SELECT $this WHERE { $this ex:p test:V }" ] .
"#,
    );
    let s = shape_by_iri(&sg, "http://e/S");
    let Some(Constraint::SparqlSelect { query, .. }) = s
        .constraints
        .iter()
        .find(|c| matches!(c, Constraint::SparqlSelect { .. }))
    else {
        panic!("SparqlSelect 约束缺失")
    };
    assert!(
        query.contains("PREFIX test: <http://test/>"),
        "本节点 declare：{query}"
    );
    assert!(
        query.contains("PREFIX ex: <http://e/>"),
        "owl:imports 传递 declare：{query}"
    );
}

// 覆盖:测试设计§2.3 SHC-063（自定义组件声明：subClassOf 传递闭包识别 +
// 参数声明（path/optional/变量名 local name）+ validator 引用展开）
#[test]
fn shc_n_component_decl_parse() {
    let sg = parse_sg(
        r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:MyComponentBase rdfs:subClassOf sh:ConstraintComponent .
ex:MyComponent a ex:MyComponentBase ;
    sh:parameter ex:MyComponent-param1 ;
    sh:validator ex:MyValidator .
ex:MyComponent-param1 a sh:Parameter ; sh:path ex:param1 ; sh:optional true .
ex:MyValidator a sh:SPARQLSelectValidator ;
    sh:select "SELECT $this WHERE { FILTER(?param1 = $this) }" .
"#,
    );
    let comps = sg.components();
    // 闭包语义下中间基类（subClassOf sh:ConstraintComponent）亦为组件——按 IRI 选择
    assert_eq!(
        comps.len(),
        2,
        "组件声明解析（subClassOf 闭包识别，基类同列）"
    );
    let c = comps
        .iter()
        .find(|c| c.iri.0 == "http://e/MyComponent")
        .expect("MyComponent 声明");
    assert_eq!(c.iri.0, "http://e/MyComponent");
    assert_eq!(c.parameters.len(), 1);
    assert_eq!(c.parameters[0].path.0, "http://e/param1");
    assert_eq!(
        c.parameters[0].var_name, "param1",
        "变量名 = path local name"
    );
    assert!(c.parameters[0].optional, "sh:optional true 解析");
    assert_eq!(c.validators.len(), 1, "validator 引用展开");
}

// 覆盖:测试设计§2.3 SHC-064（形状上组件参数调用 → SparqlComponent 约束：
// 参数值绑定 + 非 optional 参数缺席 → 组件整体跳过）
#[test]
fn shc_n_component_invocation_on_shape() {
    let mk = |shape_extra: &str| {
        parse_sg(&format!(
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:Comp rdfs:subClassOf sh:ConstraintComponent ;
    sh:parameter [ sh:path ex:requiredParam ] ;
    sh:parameter [ sh:path ex:optionalParam ; sh:optional true ] ;
    sh:validator ex:V .
ex:V a sh:SPARQLAskValidator ;
    sh:ask "ASK {{ FILTER(?value = $requiredParam) }}" .
ex:S a sh:NodeShape ; sh:targetNode ex:x ; {shape_extra}
"#,
        ))
    };
    // ① 全参数齐：组件调用 → 约束携带参数绑定（optional 缺席 → 变量不绑）
    let sg = mk("ex:requiredParam \"R\" .");
    let s = shape_by_iri(&sg, "http://e/S");
    let comp = s
        .constraints
        .iter()
        .find(|c| matches!(c, Constraint::SparqlComponent { .. }))
        .expect("组件调用应产约束");
    let Constraint::SparqlComponent { params, query, .. } = comp else {
        unreachable!()
    };
    assert!(
        params
            .iter()
            .any(|(v, t)| v == "requiredParam" && matches!(t, Term::Literal(l) if l.lexical == "R")),
        "必需参数绑定：{params:?}"
    );
    assert!(
        !params.iter().any(|(v, _)| v == "optionalParam"),
        "optional 缺席 → 变量不预绑（真 unbound 面）"
    );
    assert!(query.contains("ASK"), "ASK 查询文本");
    // ② 必需参数缺席 → 组件整体跳过（零约束）
    let sg2 = mk("ex:optionalParam \"O\" .");
    let s2 = shape_by_iri(&sg2, "http://e/S");
    assert!(
        !s2.constraints
            .iter()
            .any(|c| matches!(c, Constraint::SparqlComponent { .. })),
        "必需参数缺席 → 组件整体跳过"
    );
}

// 覆盖:测试设计§2.3 SHC-065（validator 三形态：sh:validator 通用 / nodeValidator
// 仅 node 形状 / propertyValidator 仅 property 形状——作用域过滤）
#[test]
fn shc_n_validator_scope_filter() {
    let sg = parse_sg(
        r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
ex:Comp rdfs:subClassOf sh:ConstraintComponent ;
    sh:parameter [ sh:path ex:pp ] ;
    sh:validator ex:VAny ;
    sh:nodeValidator ex:VNode ;
    sh:propertyValidator ex:VProp .
ex:VAny a sh:SPARQLSelectValidator ; sh:select "SELECT $this WHERE { }" .
ex:VNode a sh:SPARQLSelectValidator ; sh:select "SELECT $this WHERE { }" .
ex:VProp a sh:SPARQLSelectValidator ; sh:select "SELECT $this WHERE { }" .
ex:NS a sh:NodeShape ; sh:targetNode ex:x ; ex:pp "v" .
ex:PS a sh:PropertyShape ; sh:path ex:p ; ex:pp "v" .
"#,
    );
    let ns = shape_by_iri(&sg, "http://e/NS");
    let ns_comps: Vec<_> = ns
        .constraints
        .iter()
        .filter(|c| matches!(c, Constraint::SparqlComponent { .. }))
        .collect();
    assert_eq!(
        ns_comps.len(),
        2,
        "node 形状 = 通用 validator + nodeValidator"
    );
    let ps = shape_by_iri(&sg, "http://e/PS");
    let ps_comps: Vec<_> = ps
        .constraints
        .iter()
        .filter(|c| matches!(c, Constraint::SparqlComponent { .. }))
        .collect();
    assert_eq!(
        ps_comps.len(),
        2,
        "property 形状 = 通用 validator + propertyValidator"
    );
}

#[test]
fn issue_107_component_urn_parameter_names_follow_shacl_6_2_1() {
    let sg = parse_sg(
        r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
ex:UrnComp a sh:ConstraintComponent ;
    sh:parameter [ sh:path <urn:x:expectedParam> ] ;
    sh:validator [ a sh:SPARQLAskValidator ; sh:ask "ASK { FILTER($value = $expectedParam) }" ] .
ex:S a sh:NodeShape ; sh:targetNode ex:x ; <urn:x:expectedParam> "ok" .
"#,
    );
    let s = shape_by_iri(&sg, "http://e/S");
    let comp = s
        .constraints
        .iter()
        .find_map(|c| match c {
            Constraint::SparqlComponent { params, .. } => Some(params),
            _ => None,
        })
        .expect("UrnComp invoked");
    assert_eq!(comp[0].0, "expectedParam");

    let bad_quads: Vec<Quad> = TurtleParser
        .parse(
            r#"@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://e/> .
ex:BadComp a sh:ConstraintComponent ;
    sh:parameter [ sh:path <urn:singleColonOnly> ] ;
    sh:validator [ a sh:SPARQLAskValidator ; sh:ask "ASK { }" ] .
"#
            .as_bytes(),
        )
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let bad = ShapesGraph::from_quads(&bad_quads);
    assert!(
        bad.is_err(),
        "<urn:singleColonOnly> 须被 W3C SHACL §6.2.1 拒绝"
    );
}
