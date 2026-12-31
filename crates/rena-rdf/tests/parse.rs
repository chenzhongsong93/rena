use rena_rdf::parser::{
    jsonld::JsonLdParser, ntriples::NTriplesParser, turtle::TurtleParser, RdfParser,
};
use rena_rdf::term::{Literal, NamedNode, Term};

// 覆盖:测试设计§2.1 RDF-001
#[test]
fn ntriples_basic() {
    let src = "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n";
    let quads: Vec<_> = NTriplesParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    assert_eq!(
        quads[0].s,
        Term::NamedNode(NamedNode::new("http://ex.org/s"))
    );
    assert!(quads[0].g.is_none());
}

// 覆盖:测试设计§2.1 RDF-002
#[test]
fn ntriples_literal_with_lang_and_datatype() {
    let src = "<http://ex.org/s> <http://ex.org/p> \"裴澈\"@zh .\n\
               <http://ex.org/s> <http://ex.org/p> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n";
    let quads: Vec<_> = NTriplesParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 2);
    match &quads[0].o {
        Term::Literal(Literal {
            lexical,
            lang,
            datatype,
            dir: _,
        }) => {
            assert_eq!(lexical, "裴澈");
            assert_eq!(lang.as_deref(), Some("zh"));
            assert!(datatype.is_none());
        }
        t => panic!("expected lang literal, got {t:?}"),
    }
    match &quads[1].o {
        Term::Literal(Literal {
            lexical,
            lang,
            datatype,
            dir: _,
        }) => {
            assert_eq!(lexical, "42");
            assert!(lang.is_none());
            assert_eq!(
                datatype.as_ref().map(|d| d.0.as_str()),
                Some("http://www.w3.org/2001/XMLSchema#integer")
            );
        }
        t => panic!("expected typed literal, got {t:?}"),
    }
}

// 覆盖:测试设计§2.1 RDF-002 反例
#[test]
fn ntriples_reject_bad_iri() {
    let src = "<not closed <http://ex.org/p> <http://ex.org/o> .\n";
    let mut it = NTriplesParser.parse(src.as_bytes());
    assert!(it.next().unwrap().is_err());
}

// 覆盖:测试设计§2.1 RDF-003 空白节点
#[test]
fn ntriples_blank_node_object() {
    let src = "<http://ex.org/s> <http://ex.org/p> _:b0 .\n";
    let quads: Vec<_> = NTriplesParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    // 批 T ADR-T5：装载标签 per-parse 会话唯一化，断言本地名后缀
    let Term::BlankNode(id) = &quads[0].o else {
        panic!("bnode")
    };
    assert!(id.ends_with("-b0"));
}

// 覆盖:测试设计§2.1 RDF-001 Turtle 核心
#[test]
fn turtle_prefix_and_semicolon() {
    let src = "@prefix : <http://ex.org/> .\n:s a :Character ; :name \"裴澈\" ; :age 24 .\n";
    let quads: Vec<_> = TurtleParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 3);
    assert!(quads.iter().any(|q| q.p.0.ends_with("type")));
    assert!(quads
        .iter()
        .all(|q| q.s == Term::NamedNode(NamedNode::new("http://ex.org/s"))));
}

// 覆盖:测试设计§2.1 RDF-006 Turtle 数字字面量（xsd:integer）
#[test]
fn turtle_integer_literal() {
    let src = "@prefix : <http://ex.org/> .\n:s :age 24 .\n";
    let quads: Vec<_> = TurtleParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    match &quads[0].o {
        Term::Literal(Literal {
            lexical, datatype, ..
        }) => {
            assert_eq!(lexical, "24");
            assert_eq!(
                datatype.as_ref().map(|d| d.0.as_str()),
                Some("http://www.w3.org/2001/XMLSchema#integer")
            );
        }
        t => panic!("expected integer literal, got {t:?}"),
    }
}

// 覆盖:测试设计§2.1 RDF-007 Turtle 无法解析前缀报错（不 panic 做控制流）
#[test]
fn turtle_reject_unknown_prefix() {
    let src = ":s a :Character .\n";
    let mut it = TurtleParser.parse(src.as_bytes());
    assert!(it.next().unwrap().is_err());
}

// ============================================================================
// #债36（P1-I T3 补丁轮）：RDF 1.1 §3.3 plain literal ≡ xsd:string——摄入边界
// 归一为 simple literal（datatype None 为 canonical 形态，对齐 Jena 内部模型）。
// 修复前病灶：`"foo"^^xsd:string` 产 Some(datatype) 与 plain `"foo"` derived
// PartialEq 判不等（查询差分 q02/q14-q17/u03 豁免根因，ASK 级实证
// rena=false/Jena=true）。
// ============================================================================

/// 断言对象为 canonical simple literal（lexical 命中 + datatype/lang 均 None）
fn assert_simple_literal(t: &Term, lex: &str) {
    let Term::Literal(l) = t else {
        panic!("expected literal, got {t:?}")
    };
    assert_eq!(l.lexical, lex);
    assert!(
        l.datatype.is_none(),
        "canonical = simple literal（datatype None）"
    );
    assert!(l.lang.is_none());
}

// 覆盖:#债36 N-Triples 摄入归一——`"foo"^^xsd:string` 与 `"foo"` 同一 term（derived 判等）
#[test]
fn ntriples_xsd_string_canonical_equals_plain() {
    let typed = "<http://ex.org/s> <http://ex.org/p> \"foo\"^^<http://www.w3.org/2001/XMLSchema#string> .\n";
    let plain = "<http://ex.org/s> <http://ex.org/p> \"foo\" .\n";
    let qt: Vec<_> = NTriplesParser
        .parse(typed.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let qp: Vec<_> = NTriplesParser
        .parse(plain.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(qt, qp, "plain ≡ xsd:string（RDF 1.1）——摄入后应同一 term");
    assert_simple_literal(&qt[0].o, "foo");
}

// 覆盖:#债36 Turtle 摄入归一（^^xsd:string 前缀名形态，同行多宾语对照）
#[test]
fn turtle_xsd_string_canonical_equals_plain() {
    let src = "@prefix : <http://ex.org/> .\n\
               @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
               :s :p \"foo\"^^xsd:string , \"foo\" , \"bar\"^^xsd:string .\n";
    let quads: Vec<_> = TurtleParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 3);
    assert_eq!(
        quads[0].o, quads[1].o,
        "typed/plain 双形态应归一为同一 term"
    );
    assert_simple_literal(&quads[0].o, "foo");
    assert_simple_literal(&quads[2].o, "bar");
}

// 覆盖:#债36 JSON-LD 摄入归一——toRdf 对 JSON 串产 xsd:string 类型字面量，
// canonical 后应为 simple literal（示例语料 characters.jsonld 等实际摄入通路）
#[test]
fn jsonld_plain_string_canonical_simple_literal() {
    let src = r#"{"@context": {"ex": "http://ex.org/"}, "@id": "ex:s", "ex:p": "foo"}"#;
    let quads: Vec<_> = JsonLdParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    assert_simple_literal(&quads[0].o, "foo");
}

// 覆盖:#债36 非 xsd:string datatype 不受归一影响（xsd:integer 保持显式 datatype）
#[test]
fn typed_non_string_datatype_untouched() {
    let src = "<http://ex.org/s> <http://ex.org/p> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n";
    let quads: Vec<_> = NTriplesParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let Term::Literal(l) = &quads[0].o else {
        panic!("expected literal")
    };
    assert_eq!(
        l.datatype.as_ref().map(|d| d.0.as_str()),
        Some("http://www.w3.org/2001/XMLSchema#integer")
    );
}

#[test]
fn issue_119_turtle_parser_nonascii_prefix_bounded_time() {
    use std::sync::mpsc;
    use std::time::Duration;

    fn run_with_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("TurtleParser timed out")
    }

    // 1. Undeclared non-ASCII prefixes return Parse error promptly.
    for sample in [
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n碑文:癸水归槽 rdfs:comment \"注\"@zh .\n",
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n绳:窖底引绳 rdfs:comment \"注\"@zh .\n",
        "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n碑文：癸水归槽 rdfs:comment \"全角冒号\"@zh .\n",
    ] {
        let s = sample.to_string();
        let res = run_with_timeout(move || {
            TurtleParser
                .parse(s.as_bytes())
                .collect::<Result<Vec<_>, _>>()
        });
        assert!(res.is_err(), "expected Parse error for sample: {sample}");
    }

    // 2. Declared non-ASCII prefix produces Quad cleanly.
    let ok = "@prefix 碑文: <http://example.org/stele#> .\n碑文:癸水归槽 <http://ex.org/p> \"ok\"@zh .\n";
    let quads = run_with_timeout(move || {
        TurtleParser
            .parse(ok.as_bytes())
            .collect::<Result<Vec<_>, _>>()
    })
    .unwrap();
    assert_eq!(quads.len(), 1);
    assert_eq!(
        quads[0].s,
        Term::NamedNode(NamedNode::new("http://example.org/stele#癸水归槽"))
    );
}
