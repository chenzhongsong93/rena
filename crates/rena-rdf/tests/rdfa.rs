//! RDFa 核心子集解析器 + 对偶序列化器规格测试（P1 批 C T6：自实现标签扫描器，决策 D3）
//!
//! 裁剪豁免（决策 D3 同款豁免台账）：
//! - @inlist 忽略该元素 RDFa 语义（不产出错误 quad）；
//! - @role / processor graph / parseType="XMLLiteral" / 非 XML host language 不在 v1 范围；
//! - 纯文本属性值的完整文本提取列入已知偏差（roundtrip 序列化器一律用 content 属性，套件豁免）。

use rena_rdf::parser::{rdfa::RdfaParser, RdfParser};
use rena_rdf::serializer::{rdfa::RdfaSerializer, RdfSerializer};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

// 覆盖:测试设计§2.1 RDF-017（about/property/content/typeof/rel/resource 核心属性）
// 偏差登记（设计稿 bug #12）：原测试未声明 ex 前缀，ex:Character/ex:name/ex:knows 无法展开
// （无 vocab 回退且无 prefix 声明 → curie 报错被 unwrap_or_default 吞成空串，typeof 三元组
// 丢失）。按 RDFa 1.1 语法在根元素补 prefix 声明，与 rdfa_vocab_and_prefix 一致。
#[test]
fn rdfa_core_attrs() {
    let src = r#"<html prefix="ex: http://ex.org/"><body>
      <div about="http://ex.org/peiche" typeof="ex:Character">
        <span property="ex:name" content="裴澈" lang="zh">裴澈</span>
        <span property="ex:age" datatype="xsd:integer" content="24">24</span>
        <a rel="ex:knows" resource="http://ex.org/other">友</a>
      </div>
    </body></html>"#;
    let quads: Vec<_> = RdfaParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads.iter().any(|q| q.p.0.ends_with("type")));
    assert!(quads
        .iter()
        .any(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "裴澈" && l.lang.as_deref() == Some("zh"))));
    assert!(quads
        .iter()
        .any(|q| q.p.0 == "http://ex.org/knows" && q.o == nn("http://ex.org/other")));
}

// 覆盖:测试设计§2.1 RDF-018（vocab + prefix 声明展开；嵌套 about 链）
#[test]
fn rdfa_vocab_and_prefix() {
    let src = r##"<html prefix="ex: http://ex.org/" vocab="http://vocab.org/"><body>
      <div about="#s" typeof="Person">
        <span property="name">名</span>
        <span property="ex:tag">v</span>
      </div>
    </body></html>"##;
    let quads: Vec<_> = RdfaParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads.iter().any(|q| q.p.0 == "http://vocab.org/name"));
    assert!(quads.iter().any(|q| q.p.0 == "http://ex.org/tag"));
}

// 覆盖:#债36（P1-I T3 补丁轮）RDFa 摄入归一——datatype="xsd:string" 与无 datatype
// 同 canonical（simple literal，datatype None；RDF 1.1 §3.3 plain ≡ xsd:string）
#[test]
fn rdfa_xsd_string_canonical_equals_plain() {
    let src = r#"<html prefix="ex: http://ex.org/ xsd: http://www.w3.org/2001/XMLSchema#"><body>
      <div about="http://ex.org/s">
        <span property="ex:a" datatype="xsd:string" content="foo">foo</span>
        <span property="ex:b" content="foo">foo</span>
      </div>
    </body></html>"#;
    let quads: Vec<_> = RdfaParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let a = quads
        .iter()
        .find(|q| q.p.0 == "http://ex.org/a")
        .expect("ex:a 三元组缺失");
    let b = quads
        .iter()
        .find(|q| q.p.0 == "http://ex.org/b")
        .expect("ex:b 三元组缺失");
    assert_eq!(a.o, b.o, "typed/plain 双形态应归一为同一 term");
    let Term::Literal(l) = &a.o else {
        panic!("ex:a 对象应为字面量")
    };
    assert_eq!(l.lexical, "foo");
    assert!(
        l.datatype.is_none(),
        "canonical = simple literal（datatype None）"
    );
}

// 覆盖:测试设计§2.1 RDF-043（RDFa roundtrip：序列化 XHTML+RDFa → 再解析同构）
#[test]
fn rdfa_roundtrip() {
    let quads = vec![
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
        Quad {
            g: None,
            s: nn("http://ex.org/peiche"),
            p: NamedNode::new("http://ex.org/knows"),
            o: nn("http://ex.org/other"),
        },
    ];
    let mut buf = Vec::new();
    RdfaSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let back: Vec<_> = RdfaParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, quads);
}

// 覆盖:测试设计§2.1 RDF-045 反例（@inlist 等裁剪特性显式跳过不产出错误 quad）
#[test]
fn rdfa_inlist_skipped() {
    let src = r#"<div about="http://ex.org/s"><span property="http://ex.org/p" inlist="inlist">v</span></div>"#;
    let quads: Vec<_> = RdfaParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads.is_empty(), "@inlist 裁剪：忽略而非错构（决策 D3）");
}

// 批 C T6 审查修复 A：script 多块不死循环
// 原扫描器 text.to_lowercase().find("</script>") 从文档开头搜，第二个 script 块仍命中
// 第一个 </script>，i 设回已处理位置 → 无限循环。改为从当前位置 i 起搜。
// 断言：解析在合理时长内返回（不 hang），且两块 script 中间的 RDFa quad 正确产出。
#[test]
fn rdfa_multi_script_block_no_hang() {
    let src = r#"<html><body>
      <script>var a = 1;</script>
      <div about="http://ex.org/s"><span property="http://ex.org/p" content="v">v</span></div>
      <script>var b = 2;</script>
      <div about="http://ex.org/t"><span property="http://ex.org/q" content="w">w</span></div>
    </body></html>"#;
    let quads: Vec<_> = RdfaParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    // 两个 script 块之间的 RDFa quad 均正确产出（证明扫描器跨越了两块 script 而非卡死）
    assert!(quads.iter().any(|q| q.s == nn("http://ex.org/s")
        && q.p.0 == "http://ex.org/p"
        && matches!(&q.o, Term::Literal(l) if l.lexical == "v")));
    assert!(quads.iter().any(|q| q.s == nn("http://ex.org/t")
        && q.p.0 == "http://ex.org/q"
        && matches!(&q.o, Term::Literal(l) if l.lexical == "w")));
}

// 批 C T6 审查修复 B：含 & < " 的 IRI/字面量 serialize→parse 同构（实体最小反转义）
// 原解析器 parse_tag 不反转义，序列化器 esc() 把 &→&amp;、"→&quot;、<→&lt;，roundtrip
// 后值变实体原文失真。此处对属性值做最小反转义保同构。
#[test]
fn rdfa_entity_roundtrip() {
    let quads = vec![
        // IRI 含 & 和查询参数
        Quad {
            g: None,
            s: nn("http://ex.org/s?a=1&b=2"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o?x=<y>&z=\"w\""),
        },
        // 字面量含 & < "
        Quad {
            g: None,
            s: nn("http://ex.org/s?a=1&b=2"),
            p: NamedNode::new("http://ex.org/lit"),
            o: Term::Literal(Literal {
                lexical: "a&b<c\"d".into(),
                datatype: None,
                lang: None,

                dir: None,
            }),
        },
    ];
    let mut buf = Vec::new();
    RdfaSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let back: Vec<_> = RdfaParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, quads);
}
