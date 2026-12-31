//! N-Triples 全规格 + N-Quads 解析器测试（P1 批 C T1，行式严格校验基座）

use rena_rdf::parser::{nquads::NQuadsParser, ntriples::NTriplesParser, RdfParser};
use rena_rdf::term::{NamedNode, Term};

fn parse_all<P: RdfParser>(p: P, src: &str) -> Vec<Result<rena_rdf::Quad, rena_rdf::RdfError>> {
    p.parse(src.as_bytes()).collect()
}

// 覆盖:测试设计§2.1 RDF-001（N-Triples 正语法：IRI/bnode/字面量/lang/datatype）
#[test]
fn nt_full_positive() {
    let src = r#"<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .
_:b0 <http://ex.org/p> "裴澈" .
_:0b <http://ex.org/p> <http://ex.org/o> .
<http://ex.org/s> <http://ex.org/p> "chat"@fr .
<http://ex.org/s> <http://ex.org/p> "1"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://ex.org/s> <http://ex.org/p> "a\"b\\c\nd" .
<http://ex.org/s> <http://ex.org/p> "é\U0001F600" .
<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> . # 尾注释
# 注释行与空行被跳过

"#;
    let quads = parse_all(NTriplesParser, src);
    assert_eq!(quads.len(), 8);
    assert!(quads.iter().all(|q| q.is_ok()));
    // _:0b 数字开头 bnode label 合法（W3C [141s] BLANK_NODE_LABEL 首字符允许 [0-9]）；
    // 批 T ADR-T5：装载标签 per-parse 会话唯一化，断言本地名后缀
    assert!(matches!(&quads[2].as_ref().unwrap().s, Term::BlankNode(id) if id.ends_with("-0b")));
    // 行内注释（comment_following_triple）解析成功
    assert!(quads[7].is_ok());
    let q = quads[6].as_ref().unwrap();
    let Term::Literal(l) = &q.o else {
        panic!("literal")
    };
    assert_eq!(l.lexical, "é\u{1F600}"); // \u/\U 转义解码
}

// 覆盖:测试设计§2.1 RDF-002 反例（负语法必须报错，W3C negative-syntax 套件前置）
#[test]
fn nt_negative_syntax_rejected() {
    for bad in [
        "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o>", // 缺结尾 .
        "<http://ex.org/s p> <http://ex.org/p> <http://ex.org/o> .", // IRI 含空格
        "<http://ex.org/s> <http://ex.org/p> \"unclosed .",      // 未闭合引号
        "<http://ex.org/s> <http://ex.org/p> \"bad\\q\" .",      // 非法转义
        "<http://ex.org/s> <http://ex.org/p> \"bad\"xx<http://ex.org/dt> .", // 非法 ^^
        "<http://ex.org/s> <http://ex.org/p> \"x\"^^ <http://ex.org/dt> .", // ^^ 后禁止空格
        "_: <http://ex.org/p> <http://ex.org/o> .",              // 空 bnode label
        "_:-x <http://ex.org/p> <http://ex.org/o> .",            // bnode label 首字符 '-' 非法
        "<http://ex.org/s> <http://ex.org/p> \"x\"@EN_us .",     // 非法 lang tag
        "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> . garbage", // '.' 后非注释垃圾
    ] {
        let r = parse_all(NTriplesParser, bad);
        assert!(r.iter().any(|q| q.is_err()), "必须拒绝: {bad}");
    }
}

// 覆盖:测试设计§2.1 RDF-003（N-Quads：第 4 位图名，可省略）
#[test]
fn nq_with_and_without_graph() {
    let src = "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> <http://ex.org/g> .\n\
               <http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n";
    let quads: Vec<_> = parse_all(NQuadsParser, src)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads[0].g, Some(NamedNode::new("http://ex.org/g")));
    assert_eq!(quads[1].g, None);
}

// 覆盖:测试设计§2.1 RDF-003 反例（N-Quads 图名不允许字面量；N-Triples 不允许第 4 位）
#[test]
fn nq_graph_must_be_iri_or_bnode() {
    let bad = "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> \"g\" .\n";
    assert!(parse_all(NQuadsParser, bad)[0].is_err());
    let bad_nt = "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> <http://ex.org/g> .\n";
    assert!(parse_all(NTriplesParser, bad_nt)[0].is_err());
}

#[test]
fn nq_star_serializer_roundtrips_triple_terms_dir_literals_and_rejects_subject_triple() {
    use rena_rdf::parser::nquads_star::NQuadsStarParser;
    use rena_rdf::serializer::{nquads_star::NQuadsStarSerializer, RdfSerializer};
    use rena_rdf::term::{BaseDir, Literal, Quad};
    use rena_rdf::triple_term::TripleTerm;

    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("http://ex.org/alice")),
        NamedNode::new("http://ex.org/knows"),
        Term::NamedNode(NamedNode::new("http://ex.org/bob")),
    );
    let quads = vec![
        Quad {
            g: Some(NamedNode::new("http://ex.org/g1")),
            s: Term::NamedNode(NamedNode::new("http://ex.org/claim1")),
            p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            o: Term::Triple(std::sync::Arc::new(inner.clone())),
        },
        Quad {
            g: None,
            s: Term::NamedNode(NamedNode::new("http://ex.org/label")),
            p: NamedNode::new("http://ex.org/text"),
            o: Term::Literal(Literal {
                lexical: "سلام".into(),
                datatype: None,
                lang: Some("fa".into()),
                dir: Some(BaseDir::Rtl),
            }),
        },
    ];
    let mut out = Vec::new();
    NQuadsStarSerializer
        .serialize(&mut quads.iter().cloned(), &mut out)
        .unwrap();
    let parsed: Vec<Quad> = NQuadsStarParser
        .parse(&out)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(parsed, quads);

    let bad_subj = Quad::triple(
        Term::Triple(std::sync::Arc::new(inner)),
        NamedNode::new("http://ex.org/meta"),
        Term::NamedNode(NamedNode::new("http://ex.org/val")),
    );
    let mut err_buf = Vec::new();
    assert!(NQuadsStarSerializer
        .serialize(&mut std::iter::once(bad_subj), &mut err_buf)
        .is_err());
}

#[test]
fn nt_star_serializer_roundtrips_nested_triple_terms_dir_literals_and_validates() {
    use rena_rdf::parser::ntriples_star::NTriplesStarParser;
    use rena_rdf::serializer::{
        ntriples::NTriplesSerializer, NTriplesStarSerializer, RdfSerializer,
    };
    use rena_rdf::term::{BaseDir, Literal, Quad, RDF_DIR_LANG_STRING, RDF_LANG_STRING};
    use rena_rdf::triple_term::TripleTerm;

    let ground_outer_tt = TripleTerm::new(
        Term::NamedNode(NamedNode::new("http://ex.org/alice")),
        NamedNode::new("http://ex.org/quoted"),
        Term::Triple(std::sync::Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new("http://ex.org/carol")),
            NamedNode::new("http://ex.org/saying"),
            Term::Literal(Literal {
                lexical: "مرحبا".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            }),
        ))),
    );
    let leaf_tt = TripleTerm::new(
        Term::BlankNode("_:inner_b".into()),
        NamedNode::new("http://ex.org/saying"),
        Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    );
    let outer_tt = TripleTerm::new(
        Term::NamedNode(NamedNode::new("http://ex.org/alice")),
        NamedNode::new("http://ex.org/quoted"),
        Term::Triple(std::sync::Arc::new(leaf_tt.clone())),
    );
    let quads = [
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex.org/claim1")),
            NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            Term::Triple(std::sync::Arc::new(outer_tt.clone())),
        ),
        Quad::triple(
            Term::BlankNode("_:inner_b".into()),
            NamedNode::new("http://ex.org/note"),
            Term::Literal(Literal {
                lexical: "hello".into(),
                datatype: None,
                lang: Some("en-US".into()),
                dir: Some(BaseDir::Ltr),
            }),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex.org/claim2")),
            NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            Term::Triple(std::sync::Arc::new(ground_outer_tt)),
        ),
    ];

    let mut out = Vec::new();
    NTriplesStarSerializer
        .serialize(&mut quads.iter().cloned(), &mut out)
        .unwrap();
    let text = std::str::from_utf8(&out).unwrap();
    assert!(text.contains("<<(") && text.contains("@ar--rtl") && text.contains("@en-US--ltr"));

    let parsed: Vec<Quad> = NTriplesStarParser
        .parse(&out)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[1].o, quads[1].o);
    assert_eq!(parsed[2], quads[2]);
    // 同文档跨三元组与嵌套 tripleTerm 内部空白节点保持同一作用域标识
    let Term::Triple(ref back_outer) = parsed[0].o else {
        panic!("expected outer triple term");
    };
    let Term::Triple(ref back_leaf) = back_outer.o() else {
        panic!("expected inner triple term");
    };
    assert_eq!(back_leaf.s(), &parsed[1].s);
    assert_eq!(back_leaf.o(), leaf_tt.o());

    // 结合 VERSION "1.2" 声明读回等价
    let with_version = format!("VERSION \"1.2\"\n{text}");
    let parsed_ver: Vec<Quad> = NTriplesStarParser
        .parse(with_version.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(parsed_ver.len(), 3);
    assert_eq!(parsed_ver[2], quads[2]);
    assert_ne!(parsed_ver[1].s, parsed[1].s); // 两次独立解析会话 bnode 不撞名

    // 1.1 NTriplesSerializer 保持兼容契约（遇 Triple 仍报错）
    assert!(NTriplesSerializer
        .serialize(&mut std::iter::once(quads[0].clone()), &mut Vec::new())
        .is_err());

    // 负例：命名图、subject 位 Triple/Literal、无 lang 的 dir、显式 rdf:langString/dirLangString 均报错
    let mut with_graph = quads[1].clone();
    with_graph.g = Some(NamedNode::new("http://ex.org/g"));
    for bad in [
        with_graph,
        Quad::triple(
            Term::Triple(std::sync::Arc::new(outer_tt)),
            NamedNode::new("http://ex.org/p"),
            Term::NamedNode(NamedNode::new("http://ex.org/v")),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex.org/s")),
            NamedNode::new("http://ex.org/p"),
            Term::Triple(std::sync::Arc::new(TripleTerm::new(
                Term::Triple(std::sync::Arc::new(leaf_tt)),
                NamedNode::new("http://ex.org/p"),
                Term::NamedNode(NamedNode::new("http://ex.org/v")),
            ))),
        ),
        Quad::triple(
            Term::Literal(Literal {
                lexical: "bad".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
            NamedNode::new("http://ex.org/p"),
            Term::NamedNode(NamedNode::new("http://ex.org/v")),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex.org/s")),
            NamedNode::new("http://ex.org/p"),
            Term::Literal(Literal {
                lexical: "x".into(),
                datatype: None,
                lang: None,
                dir: Some(BaseDir::Rtl),
            }),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex.org/s")),
            NamedNode::new("http://ex.org/p"),
            Term::Literal(Literal {
                lexical: "x".into(),
                datatype: Some(NamedNode::new(RDF_LANG_STRING)),
                lang: None,
                dir: None,
            }),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new("http://ex.org/s")),
            NamedNode::new("http://ex.org/p"),
            Term::Literal(Literal {
                lexical: "x".into(),
                datatype: Some(NamedNode::new(RDF_DIR_LANG_STRING)),
                lang: None,
                dir: None,
            }),
        ),
    ] {
        assert!(
            NTriplesStarSerializer
                .serialize(&mut std::iter::once(bad), &mut Vec::new())
                .is_err(),
            "NTriplesStarSerializer 必须拒绝非法 1.2 输入"
        );
    }
}
