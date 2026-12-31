//! RDF/XML 解析器 + 序列化器规格测试（P1 批 C T4：striping 状态机 / roundtrip）

use rena_rdf::parser::{rdfxml::RdfXmlParser, RdfParser};
use rena_rdf::serializer::{rdfxml::RdfXmlSerializer, RdfSerializer};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

// 覆盖:测试设计§2.1 RDF-011（striping：typed node + 属性元素 + rdf:resource + 嵌套节点）
// 偏差登记（设计稿 bug #10）：设计稿断言 quads.len()==5，实际按 RDF/XML 语法应为 6
// （type / name / knows / friend 边 / 嵌套 type / age），此处按 6 修正。
// 偏差登记（设计稿 bug #11）：datatype 断言对无 datatype 字面量 unwrap 会 panic，改 is_some_and。
#[test]
fn rdfxml_striping_basic() {
    let src = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <ex:Character rdf:about="http://ex.org/peiche">
    <ex:name xml:lang="zh">裴澈</ex:name>
    <ex:knows rdf:resource="http://ex.org/other"/>
    <ex:friend><ex:Character rdf:about="http://ex.org/f"><ex:age rdf:datatype="http://www.w3.org/2001/XMLSchema#integer">24</ex:age></ex:Character></ex:friend>
  </ex:Character>
</rdf:RDF>"#;
    let quads: Vec<_> = RdfXmlParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 6);
    assert!(quads
        .iter()
        .any(|q| q.p.0 == format!("{RDF}type") && q.o == nn("http://ex.org/Character")));
    assert!(
        quads
            .iter()
            .any(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "裴澈" && l.lang.as_deref() == Some("zh")))
    );
    assert!(quads.iter().any(
        |q| matches!(&q.o, Term::Literal(l) if l.datatype.as_ref().is_some_and(|d| d.0.ends_with("integer")))
    ));
    // 嵌套节点挂边 + 嵌套 type
    assert!(quads
        .iter()
        .any(|q| q.p.0 == "http://ex.org/friend" && q.o == nn("http://ex.org/f")));
}

// 覆盖:测试设计§2.1 RDF-012（rdf:Description + rdf:nodeID + rdf:li 序号化 + 属性 as attribute）
#[test]
fn rdfxml_description_nodeid_li() {
    let src = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <rdf:Description rdf:nodeID="b0" ex:name="attr-form">
    <ex:items><rdf:Seq rdf:nodeID="s0"><rdf:li rdf:resource="http://ex.org/a"/><rdf:li rdf:resource="http://ex.org/b"/></rdf:Seq></ex:items>
  </rdf:Description>
</rdf:RDF>"#;
    let quads: Vec<_> = RdfXmlParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads.iter().any(|q| q.p.0 == format!("{RDF}_1")));
    assert!(quads.iter().any(|q| q.p.0 == format!("{RDF}_2")));
    assert!(quads.iter().any(|q| q.p.0 == "http://ex.org/name"
        && matches!(&q.o, Term::Literal(l) if l.lexical == "attr-form")));
    assert!(quads.iter().any(|q| matches!(&q.s, Term::BlankNode(_))));
}

// 覆盖:测试设计§2.1 RDF-013（rdf:parseType="Literal" → rdf:XMLLiteral）
#[test]
fn rdfxml_parse_type_literal() {
    let src = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <rdf:Description rdf:about="http://ex.org/s"><ex:html rdf:parseType="Literal"><b>bold</b></ex:html></rdf:Description>
</rdf:RDF>"#;
    let quads: Vec<_> = RdfXmlParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let Term::Literal(l) = &quads[0].o else {
        panic!()
    };
    assert_eq!(l.datatype.as_ref().unwrap().0, format!("{RDF}XMLLiteral"));
    assert!(l.lexical.contains("<b>bold</b>"));
}

// 覆盖:测试设计§2.1 RDF-041（RDF/XML roundtrip：序列化产物再解析图同构——无 bnode 时逐条相等）
#[test]
fn rdfxml_roundtrip() {
    let quads = vec![
        Quad {
            g: None,
            s: nn("http://ex.org/peiche"),
            p: NamedNode::new(format!("{RDF}type")),
            o: nn("http://ex.org/Character"),
        },
        Quad {
            g: None,
            s: nn("http://ex.org/peiche"),
            p: NamedNode::new("http://ex.org/name"),
            o: Term::Literal(Literal {
                lexical: "裴澈".into(),
                datatype: None,
                lang: Some("zh".into()),

                dir: None,
            }),
        },
    ];
    let mut buf = Vec::new();
    RdfXmlSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let back: Vec<_> = RdfXmlParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, quads);
}

// 覆盖:测试设计§2.1 RDF-045 反例（XML 不闭合必须报错；RDF/XML 序列化器遇图名报错）
#[test]
fn rdfxml_negative() {
    let bad =
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description>";
    let r: Vec<_> = RdfXmlParser.parse(bad.as_bytes()).collect();
    assert!(r.iter().any(|x| x.is_err()));
    let q = vec![Quad {
        g: Some(NamedNode::new("http://ex.org/g")),
        s: nn("http://ex.org/s"),
        p: NamedNode::new("http://ex.org/p"),
        o: nn("http://ex.org/o"),
    }];
    let mut buf = Vec::new();
    assert!(RdfXmlSerializer
        .serialize(&mut q.into_iter(), &mut buf)
        .is_err());
}

// 批 C T4 审查修复 1：lang 与 datatype 互斥（RDF 1.1 数据模型）。
// rdf:datatype 存在时 datatype 优先保留，词法作用域的 xml:lang 必须丢弃，
// 否则产出 lang+datatype 同现的非法 Literal。
// 头注释（#债36，P1-I T3 补丁轮）：RDF 1.1 §3.3 plain ≡ xsd:string，摄入归一后
// rdf:datatype="...#string" 的 canonical 形态为 datatype None（simple literal，
// 对齐 Jena）——本用例断言由 Some(xsd:string) 修正为 None；互斥语义（lang 丢弃）不变。
#[test]
fn rdfxml_lang_datatype_exclusive() {
    let src = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <rdf:Description rdf:about="http://ex.org/s">
    <ex:p xml:lang="zh" rdf:datatype="http://www.w3.org/2001/XMLSchema#string">v</ex:p>
    <ex:q xml:lang="zh">w</ex:q>
  </rdf:Description>
</rdf:RDF>"#;
    let quads: Vec<_> = RdfXmlParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    // datatype 场景：xsd:string 归一为 canonical simple literal（datatype None）且 lang == None
    let p = quads
        .iter()
        .find(|q| q.p.0 == "http://ex.org/p")
        .expect("ex:p 三元组缺失");
    let Term::Literal(l) = &p.o else {
        panic!("ex:p 对象应为字面量")
    };
    assert_eq!(l.lexical, "v");
    assert_eq!(
        l.datatype, None,
        "xsd:string 摄入归一：canonical = simple literal（#债36）"
    );
    assert_eq!(l.lang, None);
    // 对照：无 datatype 时 xml:lang 正常生效
    let q2 = quads
        .iter()
        .find(|q| q.p.0 == "http://ex.org/q")
        .expect("ex:q 三元组缺失");
    let Term::Literal(l2) = &q2.o else {
        panic!("ex:q 对象应为字面量")
    };
    assert_eq!(l2.lang.as_deref(), Some("zh"));
    assert!(l2.datatype.is_none());
}

// 批 C T4 审查修复 2：rdf-ns 谓语/类型（rdf:_1、rdf:Seq 等）统一走内置 rdf 前缀，
// 不再为 rdf 命名空间注册永不使用的多余 nsN 动态前缀声明。
#[test]
fn rdfxml_no_redundant_rdf_ns_prefix() {
    let quads = [
        Quad {
            g: None,
            s: Term::BlankNode("_:s0".into()),
            p: NamedNode::new(format!("{RDF}type")),
            o: nn(&format!("{RDF}Seq")),
        },
        Quad {
            g: None,
            s: Term::BlankNode("_:s0".into()),
            p: NamedNode::new(format!("{RDF}_1")),
            o: nn("http://ex.org/a"),
        },
        Quad {
            g: None,
            s: Term::BlankNode("_:s0".into()),
            p: NamedNode::new("http://ex.org/name"),
            o: Term::Literal(Literal {
                lexical: "v".into(),
                datatype: None,
                lang: None,

                dir: None,
            }),
        },
    ];
    let mut buf = Vec::new();
    RdfXmlSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let out = String::from_utf8(buf).unwrap();
    // rdf 命名空间只由根元素内置 xmlns:rdf 声明一次，无多余 nsN 声明指向它
    assert!(!out.contains("xmlns:ns0=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\""));
    // rdf-ns 谓语与类型提升的元素名都走 rdf 前缀
    assert!(out.contains("<rdf:_1 rdf:resource=\"http://ex.org/a\"/>"));
    assert!(out.contains("<rdf:Seq "));
    // 非 rdf 命名空间仍正常分配动态前缀
    assert!(out.contains("xmlns:ns0=\"http://ex.org/\""));
}

// 批 C T4 审查修复 3：bnode label 处理。
// - 只剥一个 "_:" 前缀（不再 trim_start_matches 剥全部连续前缀）；
// - nodeID 须为合法 NCName，含空格/特殊字符的非法 label 报错（不静默重写）。
#[test]
fn rdfxml_bnode_label_handling() {
    // 正常 label：剥一个前缀输出 nodeID
    let ok = vec![Quad {
        g: None,
        s: Term::BlankNode("_:b0".into()),
        p: NamedNode::new("http://ex.org/p"),
        o: Term::BlankNode("_:b1".into()),
    }];
    let mut buf = Vec::new();
    RdfXmlSerializer
        .serialize(&mut ok.into_iter(), &mut buf)
        .unwrap();
    let out = String::from_utf8(buf).unwrap();
    assert!(out.contains("rdf:nodeID=\"b0\""));
    assert!(out.contains("rdf:nodeID=\"b1\""));

    // 含空格的非法 label：报错而非静默输出非法 XML
    let bad = vec![Quad {
        g: None,
        s: Term::BlankNode("_:a b".into()),
        p: NamedNode::new("http://ex.org/p"),
        o: nn("http://ex.org/o"),
    }];
    let mut buf = Vec::new();
    assert!(RdfXmlSerializer
        .serialize(&mut bad.into_iter(), &mut buf)
        .is_err());

    // 连续 "_:" 前缀的 label：只剥一个前缀后仍为非法 NCName（含 ':'），报错登记；
    // 旧实现 trim_start_matches 会篡改成 "x" 静默输出。
    let tricky = vec![Quad {
        g: None,
        s: Term::BlankNode("_:_:x".into()),
        p: NamedNode::new("http://ex.org/p"),
        o: nn("http://ex.org/o"),
    }];
    let mut buf = Vec::new();
    assert!(RdfXmlSerializer
        .serialize(&mut tricky.into_iter(), &mut buf)
        .is_err());
}

#[test]
fn rdfxml_12_roundtrips_dir_and_nested_triple_terms() {
    use rena_rdf::term::BaseDir;
    use rena_rdf::triple_term::TripleTerm;

    // 两层嵌套 triple term（内层含未在顶层出现的新命名空间谓语 + rdf:type + 空白节点 + 方向标签字面量）
    let inner_tt = TripleTerm::new(
        Term::BlankNode("_:b_inner".into()),
        NamedNode::new("http://inner.example.org/label"),
        Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    );
    let mid_tt = TripleTerm::new(
        nn("http://ex.org/alice"),
        NamedNode::new("http://mid.example.org/quote"),
        Term::Triple(std::sync::Arc::new(inner_tt)),
    );
    let quads = [
        Quad {
            g: None,
            s: nn("http://ex.org/claim"),
            p: NamedNode::new(format!("{RDF}reifies")),
            o: Term::Triple(std::sync::Arc::new(mid_tt)),
        },
        Quad {
            g: None,
            s: nn("http://ex.org/claim"),
            p: NamedNode::new("http://ex.org/summary"),
            o: Term::Literal(Literal {
                lexical: "Hello".into(),
                datatype: None,
                lang: Some("en".into()),
                dir: Some(BaseDir::Ltr),
            }),
        },
        Quad {
            g: None,
            s: nn("http://ex.org/claim"),
            p: NamedNode::new("http://ex.org/emptyDir"),
            o: Term::Literal(Literal {
                lexical: "".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            }),
        },
        Quad {
            g: None,
            s: nn("http://ex.org/claim"),
            p: NamedNode::new("http://ex.org/plainLang"),
            o: Term::Literal(Literal {
                lexical: "中文".into(),
                datatype: None,
                lang: Some("zh".into()),
                dir: None,
            }),
        },
    ];

    let mut buf = Vec::new();
    RdfXmlSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let xml = String::from_utf8(buf.clone()).unwrap();
    assert!(xml.contains("rdf:version=\"1.2\""));
    assert!(xml.contains("xmlns:its=\"http://www.w3.org/2005/11/its\""));
    assert!(xml.contains("its:version=\"2.0\""));
    assert!(xml.contains("rdf:parseType=\"Triple\""));
    assert!(xml.contains("its:dir=\"rtl\"") && xml.contains("its:dir=\"ltr\""));

    let back: Vec<Quad> = RdfXmlParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back.len(), quads.len());
    // 非 bnode 部分全等，bnode 结构在 tripleTerm 内保持 BlankNode 且字面量方向无损
    assert_eq!(back[1], quads[1]);
    assert_eq!(back[2], quads[2]);
    assert_eq!(back[3], quads[3]);
    let Term::Triple(ref back_mid) = back[0].o else {
        panic!("expected outer triple term");
    };
    assert_eq!(back_mid.s(), &nn("http://ex.org/alice"));
    let Term::Triple(ref back_inner) = back_mid.o() else {
        panic!("expected nested triple term");
    };
    assert!(matches!(back_inner.s(), Term::BlankNode(_)));
    assert_eq!(
        back_inner.o(),
        &Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        })
    );
}

#[test]
fn rdfxml_11_unchanged_and_12_validation() {
    use rena_rdf::term::BaseDir;
    use rena_rdf::triple_term::TripleTerm;

    // 纯 RDF 1.1 数据不输出 rdf:version / its:*
    let q11 = vec![Quad {
        g: None,
        s: nn("http://ex.org/s"),
        p: NamedNode::new("http://ex.org/name"),
        o: Term::Literal(Literal {
            lexical: "hello".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: None,
        }),
    }];
    let mut buf11 = Vec::new();
    RdfXmlSerializer
        .serialize(&mut q11.into_iter(), &mut buf11)
        .unwrap();
    let xml11 = String::from_utf8(buf11).unwrap();
    assert!(!xml11.contains("rdf:version"));
    assert!(!xml11.contains("xmlns:its"));
    assert!(!xml11.contains("its:version"));
    assert!(!xml11.contains("its:dir"));

    // 负例：subject 位 Triple、嵌套主语位 Triple/Literal、无 lang 的 dir 均拒绝
    let tt = TripleTerm::new(
        nn("http://ex.org/a"),
        NamedNode::new("http://ex.org/p"),
        nn("http://ex.org/b"),
    );
    let bad_subj_tt = Quad::triple(
        Term::Triple(std::sync::Arc::new(tt.clone())),
        NamedNode::new("http://ex.org/p"),
        nn("http://ex.org/v"),
    );
    let bad_nested_subj_tt = Quad::triple(
        nn("http://ex.org/s"),
        NamedNode::new("http://ex.org/p"),
        Term::Triple(std::sync::Arc::new(TripleTerm::new(
            Term::Triple(std::sync::Arc::new(tt)),
            NamedNode::new("http://ex.org/p"),
            nn("http://ex.org/v"),
        ))),
    );
    let bad_orphan_dir = Quad::triple(
        nn("http://ex.org/s"),
        NamedNode::new("http://ex.org/p"),
        Term::Literal(Literal {
            lexical: "x".into(),
            datatype: None,
            lang: None,
            dir: Some(BaseDir::Rtl),
        }),
    );
    for bad in [bad_subj_tt, bad_nested_subj_tt, bad_orphan_dir] {
        assert!(RdfXmlSerializer
            .serialize(&mut std::iter::once(bad), &mut Vec::new())
            .is_err());
    }
}

#[test]
fn rdfxml_general_ref_and_whitespace_preservation() {
    let src = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <rdf:Description rdf:about="http://ex.org/s">
    <ex:spaced> a &amp; b </ex:spaced>
    <ex:tight>foo&amp;bar&lt;x&gt;&#x26;</ex:tight>
    <ex:xml rdf:parseType="Literal"><b>1 &amp; 2</b></ex:xml>
  </rdf:Description>
</rdf:RDF>"#;
    let quads: Vec<_> = RdfXmlParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let lex_of = |pred: &str| -> String {
        quads
            .iter()
            .find_map(|q| match (&q.p.0, &q.o) {
                (p, Term::Literal(l)) if p == pred => Some(l.lexical.clone()),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(lex_of("http://ex.org/spaced"), "a & b");
    assert_eq!(lex_of("http://ex.org/tight"), "foo&bar<x>&");
    assert!(lex_of("http://ex.org/xml").contains("<b>1 &amp; 2</b>"));

    let bad = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:ex="http://ex.org/">
  <rdf:Description rdf:about="http://ex.org/s"><ex:bad>&unknownentity;</ex:bad></rdf:Description>
</rdf:RDF>"#;
    assert!(RdfXmlParser.parse(bad.as_bytes()).any(|r| r.is_err()));
}
