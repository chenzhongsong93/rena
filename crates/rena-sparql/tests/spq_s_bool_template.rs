//! 批 S T5：GraphTerm BooleanLiteral 单点收口（SPQ-181）
//!
//! SPARQL 1.1 文法 `GraphTerm ::= iri | RDFLiteral | NumericLiteral | BooleanLiteral
//! | BlankNode | NIL`——true/false 是三元组主/宾位合法项。批 S T5 sht:Infer 转计分
//! 实测捕获：CONSTRUCT 模板 `$this ex:isSmall true .`（sparql/rules
//! expectedPredicate-example / temp-triples-example 规则体）落 parse_term fallthrough
//! 前缀名展开 → `cannot expand: true`（与批 J T5 VALUES 位修复同型缺口——VALUES
//! 修于 parse_data_term，模板/WHERE 位漏网；本批上提至 parse_term = GraphTerm
//! 单点收口，全位面一修全通）。
//!
//! 覆盖:测试设计§2.2 SPQ-181（① CONSTRUCT 模板宾语位 true/false 解析+翻译+执行
//! 全链；② WHERE 模式宾语位布尔匹配；③ 词边界锚——`true:x` 前缀名不误判、
//! 布尔字面量 xsd:boolean 类型钉版）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphPattern, QueryForm};
use rena_sparql::exec::{execute_algebra, Bindings};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

fn bool_lit(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}

fn int_lit(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

fn insert(s: &str, p: &str, o: Term) -> Quad {
    Quad::triple(Term::NamedNode(NamedNode::new(s)), NamedNode::new(p), o)
}

/// ① CONSTRUCT 模板宾语位 true：解析 → 翻译 → 执行全链（sht:Infer 规则体实证形态）
#[test]
fn spq_181_construct_template_bool_object() {
    let q = parse_query(
        "PREFIX ex: <http://ex.org/> CONSTRUCT { $this ex:isSmall true . } \
         WHERE { $this ex:area ?area . FILTER(?area < 10) }",
    )
    .expect("CONSTRUCT 模板布尔宾语解析");
    let alg = algebra::translate(&q).expect("翻译");
    let QueryForm::Construct { template } = &alg.form else {
        panic!("CONSTRUCT 形态");
    };
    assert_eq!(template.len(), 1);
    assert!(
        matches!(&template[0].o, rena_sparql::ast::TermPat::Literal(lex, Some(dt), None, None)
            if lex == "true" && dt.0 == XSD_BOOLEAN),
        "模板宾语 = true^^xsd:boolean，实际 {:?}",
        template[0].o
    );

    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&insert(
            "http://ex.org/r1",
            "http://ex.org/area",
            int_lit(5),
        ))
        .unwrap();
        tx.insert(&insert(
            "http://ex.org/r2",
            "http://ex.org/area",
            int_lit(50),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let rows: Vec<Bindings> = execute_algebra(&ds, &alg).expect("执行");
    let quads = rena_sparql::results::construct_to_quads(&alg, &rows);
    assert_eq!(quads.len(), 1, "仅 r1（area 5 < 10）产一条");
    assert_eq!(quads[0].o, bool_lit("true"));
    assert_eq!(quads[0].p, NamedNode::new("http://ex.org/isSmall"));
}

/// ② WHERE 模式宾语位 false/true 匹配（数据面布尔字面量等值比对）
#[test]
fn spq_181_where_pattern_bool_object() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&insert(
            "http://ex.org/a",
            "http://ex.org/flag",
            bool_lit("true"),
        ))
        .unwrap();
        tx.insert(&insert(
            "http://ex.org/b",
            "http://ex.org/flag",
            bool_lit("false"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let q = parse_query("PREFIX ex: <http://ex.org/> SELECT ?s WHERE { ?s ex:flag false . }")
        .expect("WHERE 布尔宾语解析");
    let alg = algebra::translate(&q).expect("翻译");
    let rows: Vec<Bindings> = execute_algebra(&ds, &alg).expect("执行");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get("s"),
        Some(&Term::NamedNode(NamedNode::new("http://ex.org/b")))
    );
}

/// ③ 词边界锚：`true:x` 形态前缀名不被 BooleanLiteral 臂吞（未声明前缀宽松保留
/// 为原样 IRI token——expand 宽松策略 P0 保留）
#[test]
fn spq_181_word_boundary_prefixed_name_guard() {
    let q = parse_query("PREFIX ex: <http://ex.org/> SELECT ?s WHERE { ?s ex:flag true:x . }")
        .expect("true:x 前缀名解析不落入布尔臂");
    let alg = algebra::translate(&q).expect("翻译");
    let GraphPattern::Project { inner, .. } = &alg.pattern else {
        panic!("SELECT 投影形态")
    };
    let GraphPattern::Bgp(pats) = inner.as_ref() else {
        panic!("BGP 形态")
    };
    assert!(
        matches!(&pats[0].o, rena_sparql::ast::TermPat::Iri(i) if i == "true:x"),
        "true:x 保持前缀名 token，实际 {:?}",
        pats[0].o
    );
}
