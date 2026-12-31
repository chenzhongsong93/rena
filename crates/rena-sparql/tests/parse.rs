//! SPARQL SELECT 最小解析测试（测试设计 §2.2 SPQ-001/021/031）

use rena_sparql::ast::PredicatePat;
use rena_sparql::{parse_select, QueryError};

// 覆盖:测试设计§2.2 SPQ-001（SELECT 解析：投影 + BGP）
#[test]
fn parse_simple_select() {
    let q = parse_select("SELECT ?s ?name WHERE { ?s a :Character . ?s :name ?name }").unwrap();
    assert_eq!(q.projection, vec!["s", "name"]);
    assert_eq!(q.bgp.len(), 2);
}

// 覆盖:测试设计§2.2 SPQ-021（PREFIX 展开：a → rdf:type，:pfx → 完整 IRI）
#[test]
fn parse_with_prefix() {
    let q = parse_select("PREFIX : <http://ex.org/>\nSELECT ?s WHERE { ?s a :Character }").unwrap();
    assert_eq!(
        q.bgp[0].p,
        PredicatePat::Iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_string())
    );
    assert_eq!(q.bgp[0].o.o_iri(), Some("http://ex.org/Character"));
}

// 覆盖:测试设计§2.2 SPQ-021（多条 PREFIX + 完整 <iri> 直写）
#[test]
fn parse_multiple_prefixes_and_full_iri() {
    let src = "PREFIX : <http://ex.org/>\n\
               PREFIX foaf: <http://xmlns.com/foaf/0.1/>\n\
               SELECT ?s WHERE { ?s foaf:knows <http://ex.org/peiche> }";
    let q = parse_select(src).unwrap();
    assert_eq!(
        q.bgp[0].p,
        PredicatePat::Iri("http://xmlns.com/foaf/0.1/knows".to_string())
    );
    assert_eq!(q.bgp[0].o.o_iri(), Some("http://ex.org/peiche"));
}

// 覆盖:测试设计§2.2 SPQ-031（投影作用域：投影只含声明变量，可少于 BGP 变量）
#[test]
fn parse_projection_subset_of_bgp_vars() {
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?name WHERE { ?s :name ?name }").unwrap();
    assert_eq!(q.projection, vec!["name"]);
    assert_eq!(q.bgp.len(), 1);
}

// 覆盖:测试设计§2.2 SPQ-001（字符串字面量客体）
#[test]
fn parse_literal_object() {
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s :name \"裴澈\" }").unwrap();
    assert!(
        matches!(q.bgp[0].o, rena_sparql::ast::TermPat::Literal(ref l, None, None, None) if l == "裴澈")
    );
}

// 覆盖:测试设计§2.2 SPQ-001（WHERE 关键字可省略——SPARQL 1.1 语法，批 D T9 按
// W3C 语法套件回补；此前 P0 语义"缺 WHERE → Parse"已被规范行为取代）
#[test]
fn parse_where_keyword_optional() {
    let q = parse_select("PREFIX : <http://ex/>\nSELECT ?s { ?s a :Character }").unwrap();
    assert_eq!(q.projection, vec!["s".to_string()]);
    assert_eq!(q.bgp.len(), 1);
}

// 覆盖:测试设计§2.2 SPQ-001 反例（语法残缺：缺组模式体 → Parse 错误，非 panic）
#[test]
fn parse_reject_missing_group() {
    let err = parse_select("SELECT ?s WHERE").unwrap_err();
    assert!(matches!(err, QueryError::Parse(_)));
}

// 覆盖:硬约束（变量谓语 P0 不支持 → Unsupported，非 panic）
#[test]
fn parse_variable_predicate_unsupported() {
    let err = parse_select("SELECT ?s ?o WHERE { ?s ?p ?o }").unwrap_err();
    assert!(matches!(err, QueryError::Unsupported(_)));
}

// 覆盖:硬约束（OPTIONAL/FILTER/UNION P0 不支持 → Unsupported，非 panic）
#[test]
fn parse_unsupported_constructs() {
    for src in [
        "SELECT ?s WHERE { ?s a :Character . OPTIONAL { ?s :name ?n } }",
        "SELECT ?s WHERE { ?s a :Character . FILTER(?s = :x) }",
        "SELECT ?s WHERE { { ?s a :Character } UNION { ?s a :Book } }",
    ] {
        let err = parse_select(src).unwrap_err();
        assert!(
            matches!(err, QueryError::Unsupported(_)),
            "expected Unsupported for {src}, got {err:?}"
        );
    }
}

// 覆盖:硬约束（非 SELECT 形态 → Unsupported）
#[test]
fn parse_non_select_unsupported() {
    for src in [
        "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }",
        "ASK { ?s a :Character }",
        "INSERT DATA { <http://ex/s> <http://ex/p> <http://ex/o> }",
    ] {
        let err = parse_select(src).unwrap_err();
        assert!(
            matches!(err, QueryError::Unsupported(_)),
            "expected Unsupported for {src}, got {err:?}"
        );
    }
}

struct UnlimitedTestAdmission;

impl rena_sparql::ParseAdmission for UnlimitedTestAdmission {
    type Error = std::convert::Infallible;
    fn check_on(&self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn reserve_layout_on(&self, _requested: std::alloc::Layout) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[test]
fn version_profile_negotiation_and_dual_parser_parity() {
    use rena_sparql::admitted_semantic_eq81_candidate::SemanticEq;
    use rena_sparql::{
        parse_query_admitted_on_with_version, parse_query_with_version,
        parse_update_strict_with_version, parse_update_with_version, parse_version_label,
        SparqlVersionProfile,
    };

    assert_eq!(
        parse_version_label("1.1").unwrap(),
        SparqlVersionProfile::V1_1
    );
    assert_eq!(
        parse_version_label("1.2-basic").unwrap(),
        SparqlVersionProfile::V1_2Basic
    );
    assert_eq!(
        parse_version_label("1.2").unwrap(),
        SparqlVersionProfile::V1_2
    );
    assert!(matches!(
        parse_version_label("1.0"),
        Err(QueryError::Parse(_))
    ));
    assert!(matches!(
        parse_version_label("1.3"),
        Err(QueryError::Parse(_))
    ));

    let basic_ok = "PREFIX : <http://ex/>\nVERSION \"1.2-basic\"\nSELECT (LANGDIR(\"hi\"@en--ltr) AS ?d) WHERE { ?s :p \"hi\"@en--ltr }";
    let q_orig = parse_query_with_version(basic_ok, SparqlVersionProfile::V1_2Basic).unwrap();
    let q_adm = parse_query_admitted_on_with_version(
        &UnlimitedTestAdmission,
        basic_ok,
        SparqlVersionProfile::V1_2Basic,
    )
    .unwrap();
    assert!(q_adm.semantic_eq(&q_orig));

    let v12_from_v11 = "PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s :p \"hi\"@en--ltr }";
    assert!(parse_query_with_version(v12_from_v11, SparqlVersionProfile::V1_1).is_err());
    assert!(parse_query_admitted_on_with_version(
        &UnlimitedTestAdmission,
        v12_from_v11,
        SparqlVersionProfile::V1_1,
    )
    .is_err());

    for denied_in_basic in [
        "PREFIX : <http://ex/>\nSELECT ?s WHERE { ?s :p <<( :a :b :c )>> }",
        "PREFIX : <http://ex/>\nSELECT ?s WHERE { << :a :b :c >> :q 1 }",
        "PREFIX : <http://ex/>\nSELECT ?s WHERE { :a :b :c {| :q 1 |} }",
        "PREFIX : <http://ex/>\nSELECT (TRIPLE(:a, :b, :c) AS ?t) WHERE {}",
        "VERSION \"1.2\"\nASK {}",
    ] {
        assert!(
            parse_query_with_version(denied_in_basic, SparqlVersionProfile::V1_2Basic).is_err(),
            "expected V1_2Basic rejection for {denied_in_basic}"
        );
        assert!(
            parse_query_admitted_on_with_version(
                &UnlimitedTestAdmission,
                denied_in_basic,
                SparqlVersionProfile::V1_2Basic,
            )
            .is_err(),
            "expected admitted V1_2Basic rejection for {denied_in_basic}"
        );
    }

    assert!(parse_query_with_version(
        "PREFIX : <http://ex/>\nVERSION \"1.1\"\nSELECT (LANGDIR(\"hi\"@en) AS ?d) WHERE {}",
        SparqlVersionProfile::V1_2,
    )
    .is_err());
    assert!(parse_update_with_version(
        "PREFIX : <http://ex/>\nVERSION \"1.2-basic\"\nINSERT DATA { :a :p \"hi\"@en--ltr }",
        SparqlVersionProfile::V1_2Basic,
    )
    .is_ok());
    assert!(parse_update_strict_with_version(
        "PREFIX : <http://ex/>\nINSERT DATA { << :a :p :b ~ :r >> }",
        SparqlVersionProfile::V1_2Basic,
    )
    .is_err());
}
