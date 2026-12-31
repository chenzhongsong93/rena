//! 序列化器测试（P1 批 C T2：RdfSerializer trait + NT/NQ/Turtle roundtrip）

use rena_rdf::parser::{
    nquads::NQuadsParser, ntriples::NTriplesParser, turtle::TurtleParser, RdfParser,
};
use rena_rdf::serializer::{
    nquads::NQuadsSerializer, ntriples::NTriplesSerializer, turtle::TurtleSerializer, RdfSerializer,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

fn sample_quads() -> Vec<Quad> {
    vec![
        Quad {
            g: None,
            s: Term::NamedNode(NamedNode::new("http://ex.org/s")),
            p: NamedNode::new("http://ex.org/p"),
            o: Term::Literal(Literal {
                lexical: "裴澈\n换行\"引号".into(),
                datatype: None,
                lang: Some("zh".into()),

                dir: None,
            }),
        },
        Quad {
            g: Some(NamedNode::new("http://ex.org/g")),
            s: Term::BlankNode("_:b0".into()),
            p: NamedNode::new("http://ex.org/p"),
            o: Term::NamedNode(NamedNode::new("http://ex.org/o")),
        },
    ]
}

fn roundtrip<P: RdfParser, S: RdfSerializer>(p: P, s: S, quads: &[Quad]) -> Vec<Quad> {
    let mut buf = Vec::new();
    s.serialize(&mut quads.iter().cloned(), &mut buf).unwrap();
    p.parse(&buf).collect::<Result<_, _>>().unwrap()
}

// 覆盖:测试设计§2.1 RDF-037（N-Triples roundtrip：转义无损）
#[test]
fn ntriples_roundtrip() {
    let q = sample_quads();
    assert_eq!(
        roundtrip(NTriplesParser, NTriplesSerializer, &[q[0].clone()]),
        vec![q[0].clone()]
    );
}

// 覆盖:测试设计§2.1 RDF-038（N-Quads roundtrip：图名保留）
#[test]
fn nquads_roundtrip() {
    let q = sample_quads();
    let back = roundtrip(NQuadsParser, NQuadsSerializer, &q);
    assert_eq!(back.len(), q.len());
    assert_eq!(back[0], q[0]);
    // 批 T ADR-T5：bnode 主语经会话重标签——图名/谓语/宾语全等 + 标签已重标签且本地名保留
    let Term::BlankNode(id) = &back[1].s else {
        panic!("bnode subject")
    };
    assert!(id.ends_with("-b0"));
    assert_eq!(back[1].g, q[1].g);
    assert_eq!(back[1].p, q[1].p);
    assert_eq!(back[1].o, q[1].o);
}

// 覆盖:测试设计§2.1 RDF-039（Turtle roundtrip：序列化产物再解析相等）
#[test]
fn turtle_roundtrip() {
    let q = sample_quads();
    assert_eq!(
        roundtrip(TurtleParser, TurtleSerializer, &[q[0].clone()]),
        vec![q[0].clone()]
    );
}

// 覆盖:测试设计§2.1 RDF-045 反例（Turtle 序列化器遇图名必须报错——图名归 NQ/TriG）
#[test]
fn turtle_serializer_rejects_graph() {
    let q = sample_quads();
    let mut buf = Vec::new();
    assert!(TurtleSerializer
        .serialize(&mut q.iter().cloned(), &mut buf)
        .is_err());
}

// 覆盖:datatype 字面量与控制字符转义 roundtrip（\u 转义大写 HEX 形态再解析等价）
// 头注释（#债36，P1-I T3 补丁轮）：RDF 1.1 §3.3 plain ≡ xsd:string——xsd:string
// 类型字面量摄入归一为 simple literal（datatype None，canonical；序列化随之输出
// plain 形态 `"..."`，对齐 Jena，不再输出 `"..."^^xsd:string`）。原用例输入
// Some(xsd:string) 断言 roundtrip 全等，已按归一口径修正为「输出 canonical」；
// datatype roundtrip 覆盖由第二条自定义 datatype quad 保留。
#[test]
fn ntriples_datatype_and_control_char_roundtrip() {
    let string_typed = Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("http://ex.org/s")),
        p: NamedNode::new("http://ex.org/p"),
        o: Term::Literal(Literal {
            lexical: "制表\t退格\u{8}\u{1}".into(),
            datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#string")),
            lang: None,
            dir: None,
        }),
    };
    let mut canonical = string_typed.clone();
    canonical.o = Term::Literal(Literal {
        lexical: "制表\t退格\u{8}\u{1}".into(),
        datatype: None,
        lang: None,
        dir: None,
    });
    assert_eq!(
        roundtrip(
            NTriplesParser,
            NTriplesSerializer,
            std::slice::from_ref(&string_typed)
        ),
        vec![canonical],
        "xsd:string 输入 roundtrip 后应为 canonical simple literal（#债36）"
    );
    // 非 xsd:string datatype 保持显式 roundtrip（^^<dt> 通路覆盖）
    let custom = Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("http://ex.org/s")),
        p: NamedNode::new("http://ex.org/p"),
        o: Term::Literal(Literal {
            lexical: "v".into(),
            datatype: Some(NamedNode::new("http://ex.org/dt")),
            lang: None,

            dir: None,
        }),
    };
    assert_eq!(
        roundtrip(
            NTriplesParser,
            NTriplesSerializer,
            std::slice::from_ref(&custom)
        ),
        vec![custom]
    );
}

// 覆盖:RdfFormat 分派函数映射正确性（批 H GSP Content-Type 消费前置）
#[test]
fn rdf_format_dispatch() {
    use rena_rdf::parser::RdfFormat;
    assert_eq!(
        RdfFormat::from_content_type("text/turtle; charset=utf-8"),
        Some(RdfFormat::Turtle)
    );
    assert_eq!(
        RdfFormat::from_content_type("application/n-quads"),
        Some(RdfFormat::NQuads)
    );
    assert_eq!(RdfFormat::from_content_type("text/plain"), None);
    assert_eq!(RdfFormat::from_extension("ttl"), Some(RdfFormat::Turtle));
    assert_eq!(RdfFormat::from_extension("nt"), Some(RdfFormat::NTriples));
    assert_eq!(RdfFormat::from_extension("bin"), None);
}

// 覆盖:批 P T1（ADR-P1）——dir 字面量序列化输出 `@lang--dir` 后缀
//（读回侧归 1.2 解析器 T2/T4；本锁只钉写形态）
#[test]
fn dir_literal_write_form() {
    use rena_rdf::term::BaseDir;
    let quads = vec![Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("http://ex.org/s")),
        p: NamedNode::new("http://ex.org/p"),
        o: Term::Literal(Literal {
            lexical: "Hello".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: Some(BaseDir::Ltr),
        }),
    }];
    let mut buf = Vec::new();
    NTriplesSerializer
        .serialize(&mut quads.into_iter(), &mut buf)
        .unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(
        text.contains("\"Hello\"@en--ltr"),
        "dir 字面量须以 @en--ltr 形态写出，实际: {text}"
    );
}
