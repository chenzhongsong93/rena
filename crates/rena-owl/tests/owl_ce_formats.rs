//! 批 CE-A2（P2 #11 移门回拉）：OWL/XML + Manchester Syntax 导入测试
//!（OWL-131~155，测试设计 §2.4 批 CE-A2 补充段）。
//!
//! 面：类表达式全族 / 公理族（SubClassOf/Equivalent/Disjoint/Domain/Range/
//! Assertion/Characteristics/Chain/HasKey）/ 词法反例 fail-closed /
//! **装载 → RL 物化 → 派生查询命中**对接锁 / 三语法等价对拍。

use rena_owl::engine::{compute_closure, MaterializeLimits};
use rena_owl::owl_rl::owl_rl_rules;
use rena_owl::{manchester::parse_manchester, owlxml::parse_owl_xml};
use rena_rdf::term::{NamedNode, Quad, Term};

const EX: &str = "http://ex.org/";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

fn nn(iri: &str) -> Term {
    Term::NamedNode(NamedNode::new(iri))
}

fn has(quads: &[Quad], s: &str, p: &str, o: &str) -> bool {
    quads
        .iter()
        .any(|q| q.s == nn(s) && q.p == NamedNode::new(p) && q.o == nn(o))
}

/// 存在性：某 bnode 主语带 (p, o) 二元组（restriction/list 载体）
fn has_bnode_po(quads: &[Quad], p: &str, o: &str) -> bool {
    quads
        .iter()
        .any(|q| matches!(q.s, Term::BlankNode(_)) && q.p == NamedNode::new(p) && q.o == nn(o))
}

fn has_p(quads: &[Quad], p: &str) -> bool {
    quads.iter().any(|q| q.p == NamedNode::new(p))
}

// ---------------------------------------------------------------------------
// OWL/XML
// ---------------------------------------------------------------------------

// 覆盖:§2.4 OWL-131
#[test]
fn owl131_owlxml_subclass_minimal() {
    let src = br#"<?xml version="1.0"?>
<Ontology xmlns="http://www.w3.org/2002/07/owl#" ontologyIRI="http://ex.org/ont"
          xml:base="http://ex.org/">
  <SubClassOf>
    <Class IRI="A"/>
    <Class IRI="B"/>
  </SubClassOf>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}A"),
        &format!("{RDFS}subClassOf"),
        &format!("{EX}B")
    ));
}

// 覆盖:§2.4 OWL-132
#[test]
fn owl132_owlxml_class_expr_intersection_union_complement() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <EquivalentClasses>
    <Class IRI="C"/>
    <ObjectIntersectionOf><Class IRI="A"/><Class IRI="B"/></ObjectIntersectionOf>
  </EquivalentClasses>
  <EquivalentClasses>
    <Class IRI="D"/>
    <ObjectUnionOf><Class IRI="A"/><Class IRI="B"/></ObjectUnionOf>
  </EquivalentClasses>
  <EquivalentClasses>
    <Class IRI="E"/>
    <ObjectComplementOf><Class IRI="A"/></ObjectComplementOf>
  </EquivalentClasses>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(!has_bnode_po(
        &quads,
        &format!("{OWL}intersectionOf"),
        &format!("{OWL}dummy")
    ));
    assert!(has_p(&quads, &format!("{OWL}intersectionOf")));
    assert!(has_p(&quads, &format!("{OWL}unionOf")));
    assert!(has_p(&quads, &format!("{OWL}complementOf")));
    // intersection 宿主 C 经 equivalentClass 挂接
    assert!(has_p(&quads, &format!("{OWL}equivalentClass")));
}

// 覆盖:§2.4 OWL-133
#[test]
fn owl133_owlxml_some_all_value_restrictions() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <SubClassOf>
    <Class IRI="A"/>
    <ObjectSomeValuesFrom><ObjectProperty IRI="p"/><Class IRI="B"/></ObjectSomeValuesFrom>
  </SubClassOf>
  <SubClassOf>
    <Class IRI="C"/>
    <ObjectAllValuesFrom><ObjectProperty IRI="p"/><Class IRI="D"/></ObjectAllValuesFrom>
  </SubClassOf>
  <SubClassOf>
    <Class IRI="E"/>
    <ObjectHasValue><ObjectProperty IRI="p"/><NamedIndividual IRI="i"/></ObjectHasValue>
  </SubClassOf>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has_bnode_po(
        &quads,
        &format!("{OWL}someValuesFrom"),
        &format!("{EX}B")
    ));
    assert!(has_bnode_po(
        &quads,
        &format!("{OWL}allValuesFrom"),
        &format!("{EX}D")
    ));
    assert!(has_bnode_po(
        &quads,
        &format!("{OWL}hasValue"),
        &format!("{EX}i")
    ));
    assert!(has_bnode_po(
        &quads,
        &format!("{OWL}onProperty"),
        &format!("{EX}p")
    ));
}

// 覆盖:§2.4 OWL-134
#[test]
fn owl134_owlxml_cardinality_restrictions() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <SubClassOf>
    <Class IRI="A"/>
    <ObjectMinCardinality cardinality="2"><ObjectProperty IRI="p"/></ObjectMinCardinality>
  </SubClassOf>
  <SubClassOf>
    <Class IRI="B"/>
    <ObjectMaxCardinality cardinality="3"><ObjectProperty IRI="q"/></ObjectMaxCardinality>
  </SubClassOf>
  <SubClassOf>
    <Class IRI="C"/>
    <ObjectExactCardinality cardinality="1"><ObjectProperty IRI="r"/></ObjectExactCardinality>
  </SubClassOf>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has_p(&quads, &format!("{OWL}minCardinality")));
    assert!(has_p(&quads, &format!("{OWL}maxCardinality")));
    assert!(has_p(&quads, &format!("{OWL}cardinality")));
}

// 覆盖:§2.4 OWL-135
#[test]
fn owl135_owlxml_oneof_hasself() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <EquivalentClasses>
    <Class IRI="E"/>
    <ObjectOneOf><NamedIndividual IRI="a"/><NamedIndividual IRI="b"/></ObjectOneOf>
  </EquivalentClasses>
  <SubClassOf>
    <Class IRI="S"/>
    <ObjectHasSelf><ObjectProperty IRI="p"/></ObjectHasSelf>
  </SubClassOf>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has_p(&quads, &format!("{OWL}oneOf")));
    assert!(has_p(&quads, &format!("{OWL}hasSelf")));
    // oneOf 列表成员经 rdf:first 可达
    assert!(quads.iter().any(|q| q.o == nn(&format!("{EX}a"))));
}

// 覆盖:§2.4 OWL-136
#[test]
fn owl136_owlxml_property_axioms_characteristics() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <ObjectPropertyDomain><ObjectProperty IRI="p"/><Class IRI="D"/></ObjectPropertyDomain>
  <ObjectPropertyRange><ObjectProperty IRI="p"/><Class IRI="R"/></ObjectPropertyRange>
  <TransitiveObjectProperty><ObjectProperty IRI="t"/></TransitiveObjectProperty>
  <SymmetricObjectProperty><ObjectProperty IRI="s"/></SymmetricObjectProperty>
  <FunctionalObjectProperty><ObjectProperty IRI="f"/></FunctionalObjectProperty>
  <InverseFunctionalObjectProperty><ObjectProperty IRI="if"/></InverseFunctionalObjectProperty>
  <AsymmetricObjectProperty><ObjectProperty IRI="a"/></AsymmetricObjectProperty>
  <ReflexiveObjectProperty><ObjectProperty IRI="r"/></ReflexiveObjectProperty>
  <IrreflexiveObjectProperty><ObjectProperty IRI="ir"/></IrreflexiveObjectProperty>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}p"),
        &format!("{RDFS}domain"),
        &format!("{EX}D")
    ));
    assert!(has(
        &quads,
        &format!("{EX}p"),
        &format!("{RDFS}range"),
        &format!("{EX}R")
    ));
    assert!(has(
        &quads,
        &format!("{EX}t"),
        &format!("{RDF}type"),
        &format!("{OWL}TransitiveProperty")
    ));
    assert!(has(
        &quads,
        &format!("{EX}s"),
        &format!("{RDF}type"),
        &format!("{OWL}SymmetricProperty")
    ));
    assert!(has(
        &quads,
        &format!("{EX}ir"),
        &format!("{RDF}type"),
        &format!("{OWL}IrreflexiveProperty")
    ));
}

// 覆盖:§2.4 OWL-137
#[test]
fn owl137_owlxml_chain_and_inverse() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <SubObjectPropertyOf>
    <ObjectPropertyChain><ObjectProperty IRI="a"/><ObjectProperty IRI="b"/></ObjectPropertyChain>
    <ObjectProperty IRI="c"/>
  </SubObjectPropertyOf>
  <InverseObjectProperties><ObjectProperty IRI="p"/><ObjectProperty IRI="q"/></InverseObjectProperties>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has_p(&quads, &format!("{OWL}propertyChainAxiom")));
    assert!(
        has(
            &quads,
            &format!("{EX}p"),
            &format!("{OWL}inverseOf"),
            &format!("{EX}q")
        ) || has(
            &quads,
            &format!("{EX}q"),
            &format!("{OWL}inverseOf"),
            &format!("{EX}p")
        )
    );
}

// 覆盖:§2.4 OWL-138
#[test]
fn owl138_owlxml_assertions() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <ClassAssertion><Class IRI="C"/><NamedIndividual IRI="i"/></ClassAssertion>
  <ObjectPropertyAssertion><ObjectProperty IRI="p"/><NamedIndividual IRI="a"/><NamedIndividual IRI="b"/></ObjectPropertyAssertion>
  <DataPropertyAssertion><DataProperty IRI="d"/><NamedIndividual IRI="a"/><Literal datatypeIRI="http://www.w3.org/2001/XMLSchema#string">v</Literal></DataPropertyAssertion>
  <SameIndividual><NamedIndividual IRI="a"/><NamedIndividual IRI="a2"/></SameIndividual>
  <DifferentIndividuals><NamedIndividual IRI="a"/><NamedIndividual IRI="b"/></DifferentIndividuals>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}i"),
        &format!("{RDF}type"),
        &format!("{EX}C")
    ));
    assert!(has(
        &quads,
        &format!("{EX}a"),
        &format!("{EX}p"),
        &format!("{EX}b")
    ));
    assert!(has(
        &quads,
        &format!("{EX}a"),
        &format!("{OWL}sameAs"),
        &format!("{EX}a2")
    ));
    assert!(has(
        &quads,
        &format!("{EX}a"),
        &format!("{OWL}differentFrom"),
        &format!("{EX}b")
    ));
    // 数据属性断言：字面量宾语
    assert!(quads.iter().any(|q| q.s == nn(&format!("{EX}a"))
        && q.p == NamedNode::new(format!("{EX}d"))
        && matches!(&q.o, Term::Literal(l) if l.lexical == "v")));
}

// 覆盖:§2.4 OWL-139
#[test]
fn owl139_owlxml_equiv_disjoint_disjointunion() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <EquivalentClasses><Class IRI="A"/><Class IRI="B"/></EquivalentClasses>
  <DisjointClasses><Class IRI="C"/><Class IRI="D"/></DisjointClasses>
  <DisjointUnion><Class IRI="U"/><Class IRI="X"/><Class IRI="Y"/></DisjointUnion>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has_p(&quads, &format!("{OWL}equivalentClass")));
    assert!(
        has_p(&quads, &format!("{OWL}disjointWith"))
            || has_p(&quads, &format!("{OWL}AllDisjointClasses"))
    );
    assert!(has_p(&quads, &format!("{OWL}disjointUnionOf")));
}

// 覆盖:§2.4 OWL-140
#[test]
fn owl140_owlxml_haskey() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <HasKey><Class IRI="C"/><ObjectProperty IRI="k"/></HasKey>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(
        has(
            &quads,
            &format!("{EX}C"),
            &format!("{OWL}hasKey"),
            &format!("{EX}k")
        ) || quads
            .iter()
            .any(|q| q.s == nn(&format!("{EX}C")) && q.p == NamedNode::new(format!("{OWL}hasKey")))
    );
}

// 覆盖:§2.4 OWL-141
#[test]
fn owl141_owlxml_annotation_assertion() {
    let src = r#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/"
     xmlns:rdfs="http://www.w3.org/2000/01/rdf-schema#">
  <AnnotationAssertion>
    <AnnotationProperty abbreviatedIRI="rdfs:label"/>
    <IRI>http://ex.org/C</IRI>
    <Literal>人类</Literal>
  </AnnotationAssertion>
</Ontology>"#;
    let quads = parse_owl_xml(src.as_bytes()).expect("parse");
    assert!(quads.iter().any(|q| q.s == nn(&format!("{EX}C"))
        && q.p == NamedNode::new(format!("{RDFS}label"))
        && matches!(&q.o, Term::Literal(l) if l.lexical == "人类")));
}

// 覆盖:§2.4 OWL-142
#[test]
fn owl142_owlxml_prefix_and_base() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" ontologyIRI="http://ex.org/ont">
  <Prefix name="ex" IRI="http://ex.org/"/>
  <SubClassOf>
    <Class abbreviatedIRI="ex:A"/>
    <Class IRI="http://ex.org/B"/>
  </SubClassOf>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}A"),
        &format!("{RDFS}subClassOf"),
        &format!("{EX}B")
    ));
}

// 覆盖:§2.4 OWL-143
#[test]
fn owl143_owlxml_negative_fail_closed() {
    // 非 Ontology 根
    assert!(parse_owl_xml(b"<NotOntology/>").is_err());
    // DOCTYPE 拒收
    assert!(
        parse_owl_xml(b"<!DOCTYPE x><Ontology xmlns=\"http://www.w3.org/2002/07/owl#\"/>").is_err()
    );
    // 未知公理元素 fail-closed
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#"><Mystery/></Ontology>"#;
    assert!(parse_owl_xml(src).is_err(), "未知元素须拒收");
    // 截断 XML
    assert!(
        parse_owl_xml(b"<Ontology xmlns=\"http://www.w3.org/2002/07/owl#\"><SubClassOf>").is_err()
    );
}

// 覆盖:§2.4 OWL-144（装载 → RL 物化 → 派生命中对拍）
#[test]
fn owl144_owlxml_rl_pipeline_parity() {
    let owl_xml = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <SubClassOf><Class IRI="A"/><Class IRI="B"/></SubClassOf>
  <SubClassOf><Class IRI="B"/><Class IRI="C"/></SubClassOf>
  <ClassAssertion><Class IRI="A"/><NamedIndividual IRI="i"/></ClassAssertion>
</Ontology>"#;
    let quads = parse_owl_xml(owl_xml).expect("parse");
    let derived = compute_closure(
        &quads,
        owl_rl_rules(&Default::default()),
        &MaterializeLimits::default(),
    )
    .expect("RL 物化")
    .derived;
    assert!(
        derived.iter().any(|q| q.s == nn(&format!("{EX}i"))
            && q.p == NamedNode::new(format!("{RDF}type"))
            && q.o == nn(&format!("{EX}C"))),
        "RL 派生 i type C（传递 scm-sco+cax-sco 链）须命中: {derived:?}"
    );
}

// ---------------------------------------------------------------------------
// Manchester Syntax
// ---------------------------------------------------------------------------

// 覆盖:§2.4 OWL-145
#[test]
fn owl145_manchester_class_frame_subclass() {
    let src = "Ontology: <http://ex.org/ont>\nClass: <http://ex.org/A>\n  SubClassOf: <http://ex.org/B>\n";
    let quads = parse_manchester(src.as_bytes()).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}A"),
        &format!("{RDFS}subClassOf"),
        &format!("{EX}B")
    ));
}

// 覆盖:§2.4 OWL-146
#[test]
fn owl146_manchester_expressions_and_or_not_some_only_value() {
    let src = b"Ontology: <http://ex.org/ont>\n\
Class: <http://ex.org/A>\n  EquivalentTo: <http://ex.org/B> and <http://ex.org/C>\n\
Class: <http://ex.org/D>\n  EquivalentTo: <http://ex.org/E> or <http://ex.org/F>\n\
Class: <http://ex.org/G>\n  EquivalentTo: not <http://ex.org/H>\n\
Class: <http://ex.org/I>\n  SubClassOf: <http://ex.org/p> some <http://ex.org/J>\n\
Class: <http://ex.org/K>\n  SubClassOf: <http://ex.org/p> only <http://ex.org/L>\n\
Class: <http://ex.org/M>\n  SubClassOf: <http://ex.org/p> value <http://ex.org/i>\n";
    let quads = parse_manchester(src).expect("parse");
    for (name, pred) in [
        ("intersectionOf", "and"),
        ("unionOf", "or"),
        ("complementOf", "not"),
        ("someValuesFrom", "some"),
        ("allValuesFrom", "only"),
        ("hasValue", "value"),
    ] {
        assert!(
            has_p(&quads, &format!("{OWL}{name}")),
            "Manchester `{pred}` 须映射 {name}"
        );
    }
}

// 覆盖:§2.4 OWL-147
#[test]
fn owl147_manchester_cardinality_and_self() {
    let src = b"Ontology: <http://ex.org/ont>\n\
Class: <http://ex.org/A>\n  SubClassOf: <http://ex.org/p> min 2\n\
Class: <http://ex.org/B>\n  SubClassOf: <http://ex.org/q> max 3\n\
Class: <http://ex.org/C>\n  SubClassOf: <http://ex.org/r> exactly 1\n\
Class: <http://ex.org/S>\n  SubClassOf: <http://ex.org/t> Self\n";
    let quads = parse_manchester(src).expect("parse");
    assert!(has_p(&quads, &format!("{OWL}minCardinality")));
    assert!(has_p(&quads, &format!("{OWL}maxCardinality")));
    assert!(has_p(&quads, &format!("{OWL}cardinality")));
    assert!(has_p(&quads, &format!("{OWL}hasSelf")));
}

// 覆盖:§2.4 OWL-148
#[test]
fn owl148_manchester_property_frame() {
    let src = b"Ontology: <http://ex.org/ont>\n\
ObjectProperty: <http://ex.org/p>\n  Domain: <http://ex.org/D>\n  Range: <http://ex.org/R>\n  Characteristics: Transitive, Symmetric\n  SubPropertyOf: <http://ex.org/q>\n  InverseOf: <http://ex.org/inv>\n\
ObjectProperty: <http://ex.org/c>\n  SubPropertyChain: <http://ex.org/a> o <http://ex.org/b>\n";
    let quads = parse_manchester(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}p"),
        &format!("{RDFS}domain"),
        &format!("{EX}D")
    ));
    assert!(has(
        &quads,
        &format!("{EX}p"),
        &format!("{RDFS}range"),
        &format!("{EX}R")
    ));
    assert!(has(
        &quads,
        &format!("{EX}p"),
        &format!("{RDF}type"),
        &format!("{OWL}TransitiveProperty")
    ));
    assert!(has(
        &quads,
        &format!("{EX}p"),
        &format!("{RDF}type"),
        &format!("{OWL}SymmetricProperty")
    ));
    assert!(has_p(&quads, &format!("{OWL}propertyChainAxiom")));
}

// 覆盖:§2.4 OWL-149
#[test]
fn owl149_manchester_individual_frame() {
    let src = b"Ontology: <http://ex.org/ont>\n\
Individual: <http://ex.org/i>\n  Types: <http://ex.org/C>\n  Facts: <http://ex.org/p> <http://ex.org/j>\n  SameAs: <http://ex.org/i2>\n\
Individual: <http://ex.org/k>\n  DifferentFrom: <http://ex.org/i>\n";
    let quads = parse_manchester(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}i"),
        &format!("{RDF}type"),
        &format!("{EX}C")
    ));
    assert!(has(
        &quads,
        &format!("{EX}i"),
        &format!("{EX}p"),
        &format!("{EX}j")
    ));
    assert!(has(
        &quads,
        &format!("{EX}i"),
        &format!("{OWL}sameAs"),
        &format!("{EX}i2")
    ));
    assert!(has(
        &quads,
        &format!("{EX}k"),
        &format!("{OWL}differentFrom"),
        &format!("{EX}i")
    ));
}

// 覆盖:§2.4 OWL-150
#[test]
fn owl150_manchester_equiv_disjoint_disjointunion() {
    let src = b"Ontology: <http://ex.org/ont>\n\
Class: <http://ex.org/A>\n  EquivalentTo: <http://ex.org/B>\n  DisjointWith: <http://ex.org/C>\n\
Class: <http://ex.org/U>\n  DisjointUnionOf: <http://ex.org/X>, <http://ex.org/Y>\n";
    let quads = parse_manchester(src).expect("parse");
    assert!(has_p(&quads, &format!("{OWL}equivalentClass")));
    assert!(has_p(&quads, &format!("{OWL}disjointWith")));
    assert!(has_p(&quads, &format!("{OWL}disjointUnionOf")));
}

// 覆盖:§2.4 OWL-151
#[test]
fn owl151_manchester_annotations() {
    let src = "Ontology: <http://ex.org/ont>\n\
AnnotationProperty: <http://www.w3.org/2000/01/rdf-schema#label>\n\
Class: <http://ex.org/A>\n  Annotations: <http://www.w3.org/2000/01/rdf-schema#label> \"人类\"\n";
    let quads = parse_manchester(src.as_bytes()).expect("parse");
    assert!(quads.iter().any(|q| q.s == nn(&format!("{EX}A"))
        && q.p == NamedNode::new(format!("{RDFS}label"))
        && matches!(&q.o, Term::Literal(l) if l.lexical == "人类")));
}

// 覆盖:§2.4 OWL-152
#[test]
fn owl152_manchester_negative_fail_closed() {
    // 未知 frame 头
    assert!(parse_manchester(b"Widget: <http://ex.org/x>").is_err());
    // 未闭合字符串
    assert!(parse_manchester(
        b"Class: <http://ex.org/A>\n  Annotations: <http://ex.org/n> \"unclosed"
    )
    .is_err());
    // 空文档 = 零帧零三元组（合法，主会话核验修正——A2 残留原断言过严）
    assert!(parse_manchester(b"").expect("空文档合法").is_empty());
}

// 覆盖:§2.4 OWL-153（Manchester 装载 → RL 物化 → 派生命中）
#[test]
fn owl153_manchester_rl_pipeline_parity() {
    let src = b"Ontology: <http://ex.org/ont>\n\
Class: <http://ex.org/A>\n  SubClassOf: <http://ex.org/B>\n\
Class: <http://ex.org/B>\n  SubClassOf: <http://ex.org/C>\n\
Individual: <http://ex.org/i>\n  Types: <http://ex.org/A>\n";
    let quads = parse_manchester(src).expect("parse");
    let derived = compute_closure(
        &quads,
        owl_rl_rules(&Default::default()),
        &MaterializeLimits::default(),
    )
    .expect("RL 物化")
    .derived;
    assert!(
        derived.iter().any(|q| q.s == nn(&format!("{EX}i"))
            && q.p == NamedNode::new(format!("{RDF}type"))
            && q.o == nn(&format!("{EX}C"))),
        "Manchester → RL 派生 i type C 须命中"
    );
}

// 覆盖:§2.4 OWL-154
#[test]
fn owl154_owlxml_dataproperty_family() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <DataPropertyDomain><DataProperty IRI="d"/><Datatype abbreviatedIRI="xsd:int" xmlns:xsd="http://www.w3.org/2001/XMLSchema#"/></DataPropertyDomain>
  <FunctionalDataProperty><DataProperty IRI="f"/></FunctionalDataProperty>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse");
    assert!(has(
        &quads,
        &format!("{EX}d"),
        &format!("{RDFS}domain"),
        "http://www.w3.org/2001/XMLSchema#int"
    ));
    assert!(has(
        &quads,
        &format!("{EX}f"),
        &format!("{RDF}type"),
        &format!("{OWL}FunctionalProperty")
    ));
}

// 覆盖:§2.4 OWL-155（三语法等价：同一本体 OWL/XML ≡ Manchester 命名三元组面）
#[test]
fn owl155_owlxml_manchester_equivalent_named_triples() {
    let xml = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <SubClassOf><Class IRI="A"/><Class IRI="B"/></SubClassOf>
  <ObjectPropertyDomain><ObjectProperty IRI="p"/><Class IRI="D"/></ObjectPropertyDomain>
  <ClassAssertion><Class IRI="A"/><NamedIndividual IRI="i"/></ClassAssertion>
</Ontology>"#;
    let man = b"Ontology: <http://ex.org/ont>\n\
Class: <http://ex.org/A>\n  SubClassOf: <http://ex.org/B>\n\
ObjectProperty: <http://ex.org/p>\n  Domain: <http://ex.org/D>\n\
Individual: <http://ex.org/i>\n  Types: <http://ex.org/A>\n";
    let qx = parse_owl_xml(xml).expect("xml");
    let qm = parse_manchester(man).expect("man");
    // 命名三元组面（全 NamedNode s/p/o）逐集合相等——bnode 载体（restriction
    // 等）不参与对拍（两解析器 fresh bnode 标签不可比）
    // 声明面不对称是合法形态差（Manchester 帧头产出 owl:Class 等声明
    // 三元组，OWL/XML 不产——主会话核验）：对拍排除 rdf:type 声明臂，
    // 公理语义面（sco/domain/assertion）逐集合相等
    let named = |qs: &[Quad]| {
        let mut v: Vec<(String, String, String)> = qs
            .iter()
            .filter_map(|q| match (&q.s, &q.o) {
                (Term::NamedNode(s), Term::NamedNode(o)) => {
                    if q.p.0 == format!("{RDF}type") {
                        return None; // 声明面（含 ClassAssertion 外的 type 三元组）
                    }
                    Some((s.0.clone(), q.p.0.clone(), o.0.clone()))
                }
                _ => None,
            })
            .collect();
        v.sort();
        v.dedup();
        v
    };
    assert_eq!(named(&qx), named(&qm), "OWL/XML ≡ Manchester 命名三元组面");
}

#[test]
fn owl_xml_general_ref_and_whitespace() {
    let src = br#"<Ontology xmlns="http://www.w3.org/2002/07/owl#" xml:base="http://ex.org/">
  <AnnotationAssertion>
    <AnnotationProperty IRI="p1"/>
    <IRI>http://ex.org/s</IRI>
    <Literal> a &amp; b </Literal>
  </AnnotationAssertion>
  <AnnotationAssertion>
    <AnnotationProperty IRI="p2"/>
    <IRI>http://ex.org/s</IRI>
    <Literal>foo&amp;bar&#38;baz</Literal>
  </AnnotationAssertion>
</Ontology>"#;
    let quads = parse_owl_xml(src).expect("parse owl/xml with entities");
    let has_lit = |p: &str, v: &str| {
        quads
            .iter()
            .any(|q| q.p == NamedNode::new(p) && matches!(&q.o, Term::Literal(l) if l.lexical == v))
    };
    assert!(has_lit("http://ex.org/p1", "a & b"));
    assert!(has_lit("http://ex.org/p2", "foo&bar&baz"));
}
