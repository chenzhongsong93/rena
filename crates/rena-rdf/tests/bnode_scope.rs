//! 批 T（ADR-T5，Debt #65 清偿锁）：装载面 bnode 标签 per-parse 会话唯一化。
//!
//! 威胁模型（批 N 安全深审探针）：数据图与 shapes 图各自独立解析装载，
//! 若两文档出现同标签 bnode（如数据图 `[]` 产 `_:gen1`、shapes 图显式写 `_:gen1`），
//! 装载后碰撞为同一节点 → SHACL 校验结果可被翻转。Jena/RDF4J 装载重标签同型：
//! 每次 parse 领取进程级会话序号，标签统一 `_:b{session}-{local}` 形态。
//!
//! 锁面：两次独立解析同文档 → 标签集不相交；同文档内同标签 → 同一节点；
//! 批 N 探针形态 → 不命中；四装载面（Turtle/NT/RDF-XML/JSON-LD）同口径。

use rena_rdf::parser::{
    jsonld::JsonLdParser, ntriples::NTriplesParser, rdfxml::RdfXmlParser, turtle::TurtleParser,
    RdfParser,
};
use rena_rdf::term::{Quad, Term};
use std::collections::HashSet;

fn parse_all<P: RdfParser>(p: P, src: &str) -> Vec<Quad> {
    p.parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .expect("parse")
}

fn bnode_labels(quads: &[Quad]) -> HashSet<String> {
    let mut out = HashSet::new();
    for q in quads {
        for t in [&q.s, &q.o] {
            if let Term::BlankNode(id) = t {
                out.insert(id.clone());
            }
        }
    }
    out
}

// 覆盖:Debt #65 清偿锁①（Turtle：两次独立解析同文档 → 标签集不相交）
#[test]
fn bnode_scope_turtle_two_parses_disjoint() {
    let src = "@prefix : <http://ex.org/> .\n_:a :p _:b ; :q [ :r 1 ] .\n";
    let l1 = bnode_labels(&parse_all(TurtleParser, src));
    let l2 = bnode_labels(&parse_all(TurtleParser, src));
    assert!(!l1.is_empty() && !l2.is_empty());
    assert!(
        l1.is_disjoint(&l2),
        "两次解析标签集必须不相交: {l1:?} vs {l2:?}"
    );
}

// 覆盖:Debt #65 清偿锁②（N-Triples：行式装载面同口径）
#[test]
fn bnode_scope_ntriples_two_parses_disjoint() {
    let src = "<http://ex.org/s> <http://ex.org/p> _:b0 .\n_:b0 <http://ex.org/q> _:b1 .\n";
    let l1 = bnode_labels(&parse_all(NTriplesParser, src));
    let l2 = bnode_labels(&parse_all(NTriplesParser, src));
    assert_eq!(l1.len(), 2); // 文档内 _:b0 两处引用同一节点
    assert!(l1.is_disjoint(&l2));
}

// 覆盖:Debt #65 清偿锁③（同文档内同标签同节点——唯一化不破坏文档内凝聚）
#[test]
fn bnode_scope_within_document_coherent() {
    let src = "@prefix : <http://ex.org/> .\n_:a :p _:a .\n";
    let q = parse_all(TurtleParser, src);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].s, q[0].o);
}

// 覆盖:Debt #65 清偿锁④（批 N 探针形态：数据图 fresh 与 shapes 图显式标签不再碰撞）
#[test]
fn bnode_scope_cross_document_no_collision() {
    // 数据图：匿名 bnode（fresh 路径，批 N 前产 `_:gen1`）
    let data = "@prefix : <http://ex.org/> .\n:s :leak [ :secret 1 ] .\n";
    // shapes 图：显式标签 `_:gen1`（攻击者可控面）
    let shapes = "@prefix : <http://ex.org/> .\n_:gen1 :p :o .\n";
    let dl = bnode_labels(&parse_all(TurtleParser, data));
    let sl = bnode_labels(&parse_all(TurtleParser, shapes));
    assert!(
        dl.is_disjoint(&sl),
        "跨文档 bnode 不得碰撞: {dl:?} ∩ {sl:?}"
    );
    // 会话前缀形态钉版（_:b{s}-{local}）
    assert!(dl.iter().all(|id| id.starts_with("_:b")));
    assert!(sl.iter().all(|id| id.starts_with("_:b")));
}

// 覆盖:Debt #65 清偿锁⑤（RDF-XML：fresh + nodeID 两产点同口径）
#[test]
fn bnode_scope_rdfxml_two_parses_disjoint() {
    let src = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <rdf:Description rdf:nodeID="n1"><ex:p rdf:nodeID="n2"/></rdf:Description>
  <rdf:Description><ex:q><rdf:Description/></ex:q></rdf:Description>
</rdf:RDF>"#;
    let l1 = bnode_labels(&parse_all(RdfXmlParser, src));
    let l2 = bnode_labels(&parse_all(RdfXmlParser, src));
    assert!(l1.len() >= 3, "nodeID×2 + fresh×1: {l1:?}");
    assert!(l1.is_disjoint(&l2));
}

// 覆盖:Debt #65 清偿锁⑥（JSON-LD：toRdf 生成器确定性标签经会话重标签不相交）
#[test]
fn bnode_scope_jsonld_two_parses_disjoint() {
    let src = r#"{"@context":{"ex":"http://ex.org/"},"@graph":[
      {"@id":"ex:s","ex:p":{"@id":"_:x"}},
      {"ex:q":{"@value":"v"}}
    ]}"#;
    let l1 = bnode_labels(&parse_all(JsonLdParser, src));
    let l2 = bnode_labels(&parse_all(JsonLdParser, src));
    assert!(!l1.is_empty());
    assert!(l1.is_disjoint(&l2));
}
