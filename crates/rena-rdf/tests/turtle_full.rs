//! Turtle 全规格解析器测试（P1 批 C T2：词法器 + 递归下降重写）
//!
//! 覆盖指令/@base/PREFIX/BASE、字面量全形态、bnode 属性列表、集合展开、
//! `,` 多宾语、嵌套 []、PN_LOCAL 转义、空文档、负语法报错不 panic。

use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
use rena_rdf::term::Term;

fn parse(src: &str) -> Vec<rena_rdf::Quad> {
    TurtleParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap()
}

// 覆盖:测试设计§2.1 RDF-004（指令：@prefix/@base/PREFIX/BASE，大小写两式）
#[test]
fn turtle_directives_and_base() {
    let q = parse(
        "@base <http://ex.org/base/> .\n@prefix : <http://ex.org/> .\n\
         PREFIX ex: <http://ex.org/>\n<rel/s> a ex:Thing ; :p \"v\" .\n",
    );
    assert_eq!(
        q[0].s,
        Term::NamedNode(rena_rdf::NamedNode::new("http://ex.org/base/rel/s"))
    );
    // 设计稿偏差修正：语句仅产 2 个三元组（a ex:Thing + :p "v"），指令不产三元组
    assert_eq!(q.len(), 2);
}

// 覆盖:测试设计§2.1 RDF-005（字面量全形态：长串/单引号/数字三态/布尔/lang/datatype）
#[test]
fn turtle_literals_all_forms() {
    let q = parse(
        "@prefix : <http://ex.org/> .\n:s :long \"\"\"line1\nline2\"\"\" ; :single 'x' ; :int -42 ;\n  :dec 3.14 ; :dbl 1.2e3 ; :t true ; :f false ; :lang \"chat\"@fr-CA ;\n  :dt \"1\"^^<http://www.w3.org/2001/XMLSchema#byte> .\n",
    );
    assert_eq!(q.len(), 9);
    // 设计稿偏差修正：q[0] 即 :long（主语三元组按谓语顺序产出）
    let Term::Literal(l) = &q[0].o else { panic!() };
    assert_eq!(l.lexical, "line1\nline2");
    let Term::Literal(i) = &q[2].o else { panic!() };
    assert_eq!(
        i.datatype.as_ref().unwrap().0,
        "http://www.w3.org/2001/XMLSchema#integer"
    );
    // 数字三态 datatype 校验
    let Term::Literal(d) = &q[3].o else { panic!() };
    assert_eq!(
        d.datatype.as_ref().unwrap().0,
        "http://www.w3.org/2001/XMLSchema#decimal"
    );
    let Term::Literal(db) = &q[4].o else { panic!() };
    assert_eq!(
        db.datatype.as_ref().unwrap().0,
        "http://www.w3.org/2001/XMLSchema#double"
    );
    let Term::Literal(t) = &q[5].o else { panic!() };
    assert_eq!(
        t.datatype.as_ref().unwrap().0,
        "http://www.w3.org/2001/XMLSchema#boolean"
    );
    assert_eq!(t.lexical, "true");
    // lang 字面量：与 line.rs N-Triples 解析器一致，lang 置位时 datatype 留 None
    let Term::Literal(g) = &q[7].o else { panic!() };
    assert_eq!(g.lang.as_deref(), Some("fr-CA"));
    assert!(g.datatype.is_none());
    // ^^datatype
    let Term::Literal(dt) = &q[8].o else { panic!() };
    assert_eq!(
        dt.datatype.as_ref().unwrap().0,
        "http://www.w3.org/2001/XMLSchema#byte"
    );
}

// 覆盖:测试设计§2.1 RDF-006（bnode 属性列表 [] 与集合 () 展开为 rdf:first/rest）
#[test]
fn turtle_bnode_property_list_and_collection() {
    let q = parse("@prefix : <http://ex.org/> .\n:s :p [ :a 1 ; :b 2 ] ; :list ( 1 2 3 ) .\n");
    // :s :p _:b + _:b :a 1 + _:b :b 2 + :s :list _:l0 + 3×(first+rest)
    assert_eq!(q.len(), 4 + 3 * 2);
    assert!(q
        .iter()
        .any(|x| x.p.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#first"));
    assert!(q.iter().any(
        |x| matches!(&x.o, Term::NamedNode(n) if n.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil")
    ));
}

// 覆盖:测试设计§2.1 RDF-007（`,` 多宾语、`;` 链尾空段、嵌套 []）
#[test]
fn turtle_comma_and_nested_bnode() {
    let q = parse("@prefix : <http://ex.org/> .\n:s :p :o1 , :o2 ; :q [ :r [ :s 1 ] ] ; .\n");
    assert_eq!(q.len(), 2 + 3);
}

// 覆盖:测试设计§2.1 RDF-008 反例（未声明前缀/缺宾语）
#[test]
fn turtle_negative() {
    for bad in [
        ":s :p :o .",                            // 未声明 : 前缀
        "@prefix : <http://ex.org/> .\n:s :p .", // 缺宾语
    ] {
        let r: Vec<_> = TurtleParser.parse(bad.as_bytes()).collect();
        assert!(r.iter().any(|x| x.is_err()), "必须拒绝: {bad}");
    }
}

// 覆盖:空文档与纯注释文档（合法，产 0 三元组）
#[test]
fn turtle_empty_and_comment_only() {
    assert_eq!(parse("").len(), 0);
    assert_eq!(parse("# 只有注释\n  # 又一行\n").len(), 0);
}

// 覆盖:PN_LOCAL 转义（`\:name` 类本地名转义按 W3C PN_LOCAL_ESC 解码）
#[test]
fn turtle_pname_local_escape() {
    let q = parse("@prefix : <http://ex.org/> .\n:s :p\\:name 1 .\n");
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].p.0, "http://ex.org/p:name");
}

// 覆盖:Turtle 内 `_:label` 空白节点（BLANK_NODE_LABEL 主宾两可）
#[test]
fn turtle_bnode_label() {
    let q = parse("@prefix : <http://ex.org/> .\n_:b0 :p _:b1 .\n");
    assert_eq!(q.len(), 1);
    // 批 T ADR-T5：装载标签 per-parse 会话唯一化，断言本地名后缀
    let Term::BlankNode(s) = &q[0].s else {
        panic!("bnode")
    };
    let Term::BlankNode(o) = &q[0].o else {
        panic!("bnode")
    };
    assert!(s.ends_with("-b0") && o.ends_with("-b1"));
}

// 覆盖:空集合 () → rdf:nil；空 bnode [] 不产额外三元组
#[test]
fn turtle_empty_collection_and_bnode() {
    let q = parse("@prefix : <http://ex.org/> .\n:s :list () ; :b [] .\n");
    assert_eq!(q.len(), 2);
    assert!(
        matches!(&q[0].o, Term::NamedNode(n) if n.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil")
    );
    assert!(matches!(&q[1].o, Term::BlankNode(_)));
}

// 覆盖:语句结束符 '.' 与本地名结尾 '.' 的分辨（`:o.` 无空格形态）
#[test]
fn turtle_local_trailing_dot() {
    let q = parse("@prefix : <http://ex.org/> .\n:s :p :o.\n:s :p :a.b .\n");
    assert_eq!(q.len(), 2);
    assert_eq!(
        q[0].o,
        Term::NamedNode(rena_rdf::NamedNode::new("http://ex.org/o"))
    );
    assert_eq!(
        q[1].o,
        Term::NamedNode(rena_rdf::NamedNode::new("http://ex.org/a.b"))
    );
}

// 覆盖:批 F T5 bug 修复回归（bnode 主语 POL 省略，class-002 背书）
// 顶层 `[ rdf:type <http://e/A> ].`（blankNodePropertyList 主语省略 predicateObjectList，
// Turtle [6]）解析成功得一条三元组。
#[test]
fn turtle_bnode_subject_omitted_pol() {
    let q = parse("[ <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/A> ].\n");
    assert_eq!(q.len(), 1);
    assert!(matches!(q[0].s, Term::BlankNode(_)));
    assert_eq!(
        q[0].o,
        Term::NamedNode(rena_rdf::NamedNode::new("http://e/A"))
    );
}

// 覆盖:批 F T5 评审 Minor 1 负向锁定（optional_po 收紧 LParen）
// 集合主语 `( <http://e/a> ).` 顶层省略 predicateObjectList 非法（Turtle [6] 仅
// blankNodePropertyList 分支允许省略），应 Parse 错误。
#[test]
fn turtle_collection_subject_omitted_pol_rejected() {
    let src = "( <http://e/a> ).\n";
    let r: Vec<_> = TurtleParser.parse(src.as_bytes()).collect();
    assert!(
        r.iter().any(|x| x.is_err()),
        "collection subject without predicateObjectList must be rejected"
    );
}
