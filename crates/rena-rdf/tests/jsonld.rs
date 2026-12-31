//! JSON-LD 解析器 + 序列化器规格测试（P1 批 C T5：json-ld crate 适配 / 展开式序列化 / roundtrip）

use rena_rdf::parser::{jsonld::JsonLdParser, RdfParser};
use rena_rdf::serializer::{jsonld::JsonLdSerializer, RdfSerializer};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

// 覆盖:测试设计§2.1 RDF-014（@context 展开 + @type + @id + 值对象）
#[test]
fn jsonld_expand_basic() {
    let src = r#"{
      "@context": {"ex": "http://ex.org/", "name": {"@id": "ex:name", "@language": "zh"}},
      "@id": "http://ex.org/peiche",
      "@type": "ex:Character",
      "name": "裴澈",
      "ex:age": {"@value": "24", "@type": "http://www.w3.org/2001/XMLSchema#integer"}
    }"#;
    let quads: Vec<_> = JsonLdParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 3);
    assert!(quads.iter().any(
        |q| q.p.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
            && q.o == nn("http://ex.org/Character")
    ));
    assert!(
        quads
            .iter()
            .any(|q| matches!(&q.o, Term::Literal(l) if l.lexical == "裴澈" && l.lang.as_deref() == Some("zh")))
    );
    // 偏差登记（设计稿 bug #12，与 T4 #11 同类）：原断言 `l.datatype.as_ref().unwrap()`
    // 对无 datatype 的字面量（此例 name）会 panic 而非返回 false；改 is_some_and。
    assert!(
        quads
            .iter()
            .any(|q| matches!(&q.o, Term::Literal(l) if l.datatype.as_ref().is_some_and(|d| d.0.ends_with("integer"))))
    );
}

// 覆盖:测试设计§2.1 RDF-015（@graph 为图名——quad 格式通路）
#[test]
fn jsonld_named_graph() {
    let src = r#"{
      "@context": {"ex": "http://ex.org/"},
      "@graph": [
        {"@id": "ex:g", "ex:has": {"@id": "ex:graph"}},
        {"@graph": [{"@id": "ex:s", "ex:p": {"@id": "ex:o"}}], "@id": "ex:namedG"}
      ]
    }"#;
    let quads: Vec<_> = JsonLdParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads
        .iter()
        .any(|q| q.g == Some(NamedNode::new("http://ex.org/namedG"))));
    assert!(quads.iter().any(|q| q.g.is_none()));
    assert!(JsonLdParser.supports_graphs());
}

// 覆盖:测试设计§2.1 RDF-016（@list 展开为 rdf:first/rest 链）
#[test]
fn jsonld_list() {
    let src = r#"{"@context": {"ex": "http://ex.org/"},
      "@id": "ex:s", "ex:items": {"@list": ["a", "b"]}}"#;
    let quads: Vec<_> = JsonLdParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(quads.iter().any(|q| q.p.0.ends_with("first")));
    assert!(quads.iter().any(|q| q.p.0.ends_with("rest")));
}

// 覆盖:测试设计§2.1 RDF-042（JSON-LD roundtrip：自实现展开式序列化 → 再解析图同构）
#[test]
fn jsonld_roundtrip() {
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
            g: Some(NamedNode::new("http://ex.org/g")),
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/p"),
            o: nn("http://ex.org/o"),
        },
    ];
    let mut buf = Vec::new();
    JsonLdSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let back: Vec<_> = JsonLdParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, quads);
}

// 覆盖:测试设计§2.1 RDF-045 反例（坏 JSON / 远程 @context 离线拒绝）
#[test]
fn jsonld_negative() {
    let bad = "{not json";
    let r: Vec<_> = JsonLdParser.parse(bad.as_bytes()).collect();
    assert!(r.iter().any(|x| x.is_err()));
    let remote = r#"{"@context": "https://schema.org/", "@id": "ex:s"}"#;
    let r: Vec<_> = JsonLdParser.parse(remote.as_bytes()).collect();
    assert!(
        r.iter().any(|x| x.is_err()),
        "远程 @context 必须离线拒绝（决策 D1）"
    );
}

#[test]
fn jsonld_preserves_directional_language_literal_direction() {
    use rena_rdf::term::BaseDir;
    let q = Quad {
        g: Some(NamedNode::new("http://ex.org/g")),
        s: nn("http://ex.org/s"),
        p: NamedNode::new("http://ex.org/title"),
        o: Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    };
    let mut buf = Vec::new();
    JsonLdSerializer
        .serialize(&mut std::iter::once(q), &mut buf)
        .unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    let val_obj = &doc["@graph"][0]["@graph"][0]["http://ex.org/title"][0];
    assert_eq!(val_obj["@value"], "مرحبا");
    assert_eq!(val_obj["@language"], "ar");
    assert_eq!(val_obj["@direction"], "rtl");
}

#[test]
fn jsonld_direction_roundtrip_and_i18n_datatype() {
    use rena_rdf::term::BaseDir;
    let quads = vec![
        Quad {
            g: None,
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/ar"),
            o: Term::Literal(Literal {
                lexical: "مرحبا".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            }),
        },
        Quad {
            g: Some(NamedNode::new("http://ex.org/g")),
            s: nn("http://ex.org/s"),
            p: NamedNode::new("http://ex.org/en"),
            o: Term::Literal(Literal {
                lexical: "hello".into(),
                datatype: None,
                lang: Some("en-US".into()),
                dir: Some(BaseDir::Ltr),
            }),
        },
    ];
    let mut buf = Vec::new();
    JsonLdSerializer
        .serialize(&mut quads.iter().cloned(), &mut buf)
        .unwrap();
    let back: Vec<_> = JsonLdParser.parse(&buf).collect::<Result<_, _>>().unwrap();
    assert_eq!(back, quads);

    // 显式 i18n datatype 映射为带 dir 的 Literal；无语言 @direction 映射为 i18n#_rtl（不违反 dir⇒lang 不变量）
    let i18n_src = r#"{
      "@id": "http://ex.org/doc",
      "http://ex.org/titled": { "@value": "عنوان", "@type": "https://www.w3.org/ns/i18n#ar_rtl" },
      "http://ex.org/nolang": { "@value": "rtl only", "@direction": "rtl" }
    }"#;
    let parsed: Vec<_> = JsonLdParser
        .parse(i18n_src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(parsed.iter().any(|q| {
        q.p.0 == "http://ex.org/titled"
            && q.o
                == Term::Literal(Literal {
                    lexical: "عنوان".into(),
                    datatype: None,
                    lang: Some("ar".into()),
                    dir: Some(BaseDir::Rtl),
                })
    }));
    assert!(parsed.iter().any(|q| {
        q.p.0 == "http://ex.org/nolang"
            && q.o
                == Term::Literal(Literal {
                    lexical: "rtl only".into(),
                    datatype: Some(NamedNode::new("https://www.w3.org/ns/i18n#_rtl")),
                    lang: None,
                    dir: None,
                })
    }));
}

#[allow(dead_code)]
#[path = "w3c_runner/mod.rs"]
mod w3c_runner;

#[test]
fn jsonld_w3c_tdi01_through_tdi13_all_pass() {
    let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/w3c/jsonld/toRdf-manifest.jsonld");
    let m = w3c_runner::load_manifest(&manifest_path).unwrap();
    let di_entries: Vec<_> = m
        .entries
        .iter()
        .filter(|e| e.id.starts_with("#tdi"))
        .collect();
    assert_eq!(
        di_entries.len(),
        13,
        "W3C json-ld #tdi01..#tdi13 应全在清单内"
    );
    for e in di_entries {
        w3c_runner::check_entry("jsonld", e)
            .unwrap_or_else(|err| panic!("JSON-LD @direction 用例失败: {err}"));
    }
}
