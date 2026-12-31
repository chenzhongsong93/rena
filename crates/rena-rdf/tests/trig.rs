//! TriG 解析器 + 序列化器规格测试（批 C T3）
//!
//! 覆盖：显式 `GRAPH` 关键字与 `<g> { }` 简写两式、默认图语句与图块混排、
//! 同图名多块追加、图块内嵌套结构（bnode 属性列表/集合）、空图块、roundtrip 等价、
//! 负例（缺右括号 / bnode 图名）。

use rena_rdf::parser::{trig::TriGParser, RdfParser};
use rena_rdf::serializer::{trig::TriGSerializer, RdfSerializer};
use rena_rdf::term::{NamedNode, Quad, Term};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

// 覆盖:测试设计§2.1 RDF-009（TriG：默认图裸块 + 命名图块 + GRAPH 关键字 + 图名复用多块合并）
#[test]
fn trig_mixed_blocks() {
    let src = "@prefix : <http://ex.org/> .\n\
               :s :p :o1 .\n\
               :g1 { :s :p :o2 . :s2 :p :o3 . }\n\
               GRAPH :g2 { :s :p :o4 . }\n\
               :g1 { :s :p :o5 . }\n";
    let quads: Vec<_> = TriGParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    // 1 条默认图 + 2 条 g1 首块 + 1 条 g2 + 1 条 g1 复用块，共 5 条
    // （设计稿断言 6 条系计数笔误，按实际语义校正为 5，见批 C T3 汇报）
    assert_eq!(quads.len(), 5);
    assert_eq!(quads[0].g, None);
    assert_eq!(quads[1].g, Some(NamedNode::new("http://ex.org/g1")));
    assert_eq!(quads[3].g, Some(NamedNode::new("http://ex.org/g2")));
    assert_eq!(quads[4].g, Some(NamedNode::new("http://ex.org/g1"))); // 复用图名第二块
}

// 覆盖:测试设计§2.1 RDF-009 扩展（命名图块内允许 bnode 属性列表与集合，quad 落当前图）
#[test]
fn trig_nested_constructs_in_graph() {
    let src = "@prefix : <http://ex.org/> .\n:g { :s :list ( 1 2 ) . }\n";
    let quads: Vec<_> = TriGParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads
        .iter()
        .all(|q| q.g == Some(NamedNode::new("http://ex.org/g"))));
    assert_eq!(quads.len(), 1 + 2 * 2); // :s :list _:h + 2×(first+rest)
}

// 覆盖:空图块合法（产出 0 条 quad，不报错）
#[test]
fn trig_empty_graph_block() {
    let src = "@prefix : <http://ex.org/> .\n:g { }\nGRAPH :h {}\n:s :p :o .\n";
    let quads: Vec<_> = TriGParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    assert_eq!(quads[0].g, None);
}

// 覆盖:测试设计§2.1 RDF-040（TriG roundtrip：默认图/命名图混排序列化再解析相等）
#[test]
fn trig_roundtrip() {
    let quads = vec![
        Quad {
            g: None,
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o1"),
        },
        Quad {
            g: Some(NamedNode::new("http://ex.org/g")),
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o2"),
        },
    ];
    let mut buf = Vec::new();
    TriGSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let back: Vec<_> = TriGParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, quads);
}

// 覆盖:序列化器同图名多块聚合成单块（输入乱序，输出按图名分组）
#[test]
fn trig_serialize_groups_by_graph() {
    let g = |i: &str| Some(NamedNode::new(i));
    let quads = vec![
        Quad {
            g: g("http://ex.org/g2"),
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o1"),
        },
        Quad {
            g: None,
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o2"),
        },
        Quad {
            g: g("http://ex.org/g1"),
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o3"),
        },
        Quad {
            g: g("http://ex.org/g2"),
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o4"),
        },
    ];
    let mut buf = Vec::new();
    TriGSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let text = String::from_utf8(buf).unwrap();
    // 默认图裸行先行；命名图按 IRI 排序各一块；g2 的两条 quad 聚在同一块内
    let g1_open = text.matches("<http://ex.org/g1> {").count();
    let g2_open = text.matches("<http://ex.org/g2> {").count();
    assert_eq!(g1_open, 1);
    assert_eq!(g2_open, 1);
    // roundtrip 后 quad 集合相等（顺序变：默认图在前、图块按名排序）
    let back: Vec<_> = TriGParser
        .parse(text.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let sorted = |mut v: Vec<Quad>| {
        v.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        v
    };
    assert_eq!(sorted(back), sorted(quads));
}

#[test]
fn trig_star_serializer_roundtrips_graphs_nested_triple_terms_reifiers_and_dir() {
    use rena_rdf::parser::trig::TriGStarParser;
    use rena_rdf::serializer::TriGStarSerializer;
    use rena_rdf::term::{BaseDir, Literal};
    use rena_rdf::triple_term::TripleTerm;

    // 从含 VERSION "1.2"、reifier `~`、`{| |}` 注解、嵌套 `<<( )>>` 与 `@lang--dir` 的 TriG 解析后再 roundtrip
    let input = r#"VERSION "1.2"
PREFIX : <http://ex.org/>
:alice :says "السلام عليكم"@ar--rtl .
:alice :knows :bob ~ :reifier1 {| :certainty "high"@en--ltr |} .
:g1 {
  :claim :about <<( :alice :nested <<( :bob :note "note"@he--rtl )>> )>> .
}
"#;
    let parsed_in: Vec<Quad> = TriGStarParser
        .parse(input.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(parsed_in.len() >= 4);

    let mut out = Vec::new();
    TriGStarSerializer
        .serialize(&mut parsed_in.iter().cloned(), &mut out)
        .unwrap();
    let text = std::str::from_utf8(&out).unwrap();
    assert!(text.contains("<http://ex.org/g1> {"));
    assert!(text.contains("<<( <http://ex.org/alice>"));
    assert!(text.contains("@ar--rtl") && text.contains("@en--ltr") && text.contains("@he--rtl"));

    let parsed_back: Vec<Quad> = TriGStarParser
        .parse(text.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let sorted = |mut v: Vec<Quad>| {
        v.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        v
    };
    assert_eq!(sorted(parsed_back), sorted(parsed_in));

    // 1.1 TriGSerializer 遇 Triple 仍报错，不破坏既有契约
    let tt = TripleTerm::new(
        nn("http://ex.org/a"),
        NamedNode::new("http://ex.org/b"),
        nn("http://ex.org/c"),
    );
    let with_tt = Quad::triple(
        nn("http://ex.org/r"),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        Term::Triple(std::sync::Arc::new(tt.clone())),
    );
    assert!(TriGSerializer
        .serialize(&mut std::iter::once(with_tt), &mut Vec::new())
        .is_err());

    // 负例：subject 位 Triple、无 lang 的 dir 必须拒绝
    let bad_subj = Quad::triple(
        Term::Triple(std::sync::Arc::new(tt)),
        NamedNode::new("http://ex.org/p"),
        nn("http://ex.org/o"),
    );
    let bad_dir = Quad::triple(
        nn("http://ex.org/s"),
        NamedNode::new("http://ex.org/p"),
        Term::Literal(Literal {
            lexical: "x".into(),
            datatype: None,
            lang: None,
            dir: Some(BaseDir::Ltr),
        }),
    );
    for bad in [bad_subj, bad_dir] {
        assert!(TriGStarSerializer
            .serialize(&mut std::iter::once(bad), &mut Vec::new())
            .is_err());
    }
}

// 覆盖:测试设计§2.1 RDF-010 反例（图块缺右括号 / 默认图语句带多余图名位）
#[test]
fn trig_negative() {
    let bad = "@prefix : <http://ex.org/> .\n:g { :s :p :o .\n"; // 缺 }
    let r: Vec<_> = TriGParser.parse(bad.as_bytes()).collect();
    assert!(r.iter().any(|x| x.is_err()));
}

// 覆盖:bnode 图名 v1 不支持（与 T1 N-Quads 一致报错）
#[test]
fn trig_bnode_graph_name_rejected() {
    let bad = "@prefix : <http://ex.org/> .\n_:g { :s :p :o . }\n";
    let r: Vec<_> = TriGParser.parse(bad.as_bytes()).collect();
    assert!(r.iter().any(|x| x.is_err()));
}

// 覆盖:supports_graphs() == true、format() == TriG
#[test]
fn trig_format_flags() {
    assert!(TriGParser.supports_graphs());
    assert_eq!(TriGParser.format(), rena_rdf::parser::RdfFormat::TriG);
    assert_eq!(TriGSerializer.format(), rena_rdf::parser::RdfFormat::TriG);
}

// 覆盖:批 F T5 bug 修复回归（图块内 bnode 主语 POL 省略，class-002 背书）
// 图块内 `[ rdf:type <http://e/A> ]`（blankNodePropertyList 主语省略
// predicateObjectList，`}` 前收尾）解析成功得一条 quad 落当前图。
#[test]
fn trig_bnode_subject_omitted_pol_in_graph_block() {
    let src = "@prefix : <http://ex.org/> .\n\
               :g { [ <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/A> ] }\n";
    let quads: Vec<_> = TriGParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 1);
    assert!(matches!(quads[0].s, Term::BlankNode(_)));
    assert_eq!(quads[0].o, nn("http://e/A"));
    assert_eq!(quads[0].g, Some(NamedNode::new("http://ex.org/g")));
}

// 覆盖:批 F T5 评审 Minor 1 负向锁定（optional_po 收紧 LParen，图块内同规则）
// 图块内集合主语省略 predicateObjectList 非法，应报错。
#[test]
fn trig_collection_subject_omitted_pol_rejected() {
    let src = "@prefix : <http://ex.org/> .\n:g { ( :a ) . }\n";
    let r: Vec<_> = TriGParser.parse(src.as_bytes()).collect();
    assert!(
        r.iter().any(|x| x.is_err()),
        "collection subject without predicateObjectList in graph block must be rejected"
    );
}
