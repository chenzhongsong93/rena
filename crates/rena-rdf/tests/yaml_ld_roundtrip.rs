use rena_rdf::error::RdfError;
use rena_rdf::parser::trig::TriGParser;
use rena_rdf::parser::yaml_ld::{yaml_ld_to_json, ToonParser, YamlLdParser};
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::serializer::jsonld::JsonLdSerializer;
use rena_rdf::serializer::{ensure_no_triple_terms_for_format, RdfSerializer, TriGStarSerializer};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use std::collections::BTreeSet;
use std::sync::Arc;

#[test]
fn yaml_ld_roundtrips_with_trig_12_and_zero_srl_loss() {
    let srl_body = "RULE x:规则-两难 {\n  ?a x:两难 ?b .\n} WHERE {\n  ?a x:位于 ?loc .\n  ?b x:位于 ?loc .\n}";
    let yaml_doc = r#""@context":
  rmeta: https://rena.xingdongweitu.com/meta#
  rdfs:  http://www.w3.org/2000/01/rdf-schema#
  xsd:   http://www.w3.org/2001/XMLSchema#
  x:     https://example.org/ns/xianxia#
  subClassOf:    { "@id": rdfs:subClassOf,    "@type": "@id" }
  subPropertyOf: { "@id": rdfs:subPropertyOf, "@type": "@id" }
  domain:        { "@id": rdfs:domain,        "@type": "@id" }
  salience:      { "@id": rmeta:salience,     "@type": xsd:decimal }
  validFrom:     { "@id": rmeta:validFrom,    "@type": xsd:nonNegativeInteger }
  srl:           { "@id": rmeta:srl,          "@type": rmeta:SRLText }
"@graph":
  - { "@id": x:修士, subClassOf: rmeta:Perspective }
  - { "@id": x:位于, subPropertyOf: rmeta:coPresence, domain: x:修士 }
  - { "@id": x:两难, subPropertyOf: rmeta:signal, salience: "0.90" }
  - "@id": x:规则-两难
    "@type": rmeta:Rule
    validFrom: 0
    srl: |-
      RULE x:规则-两难 {
        ?a x:两难 ?b .
      } WHERE {
        ?a x:位于 ?loc .
        ?b x:位于 ?loc .
      }
"#;

    // 验证原始十进制数字 0.90 词法在 yaml_ld_to_json 中不丢尾部零
    let raw_num_json = yaml_ld_to_json("salience: 0.90\n").unwrap();
    assert_eq!(raw_num_json, r#"{"salience":0.90}"#);

    let quads: Vec<Quad> = YamlLdParser
        .parse(yaml_doc.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("YAML-LD must parse cleanly");
    assert!(quads.len() >= 6);

    // 断言 rmeta:srl 字面量逐字节 loss_ratio == 0
    let srl_lit = quads
        .iter()
        .find(|q| q.p.0 == "https://rena.xingdongweitu.com/meta#srl")
        .map(|q| match &q.o {
            Term::Literal(l) => l.lexical.as_str(),
            other => panic!("expected literal, got {other:?}"),
        })
        .expect("must contain rmeta:srl quad");
    assert_eq!(srl_lit, srl_body);

    // TriG 1.2 无损导出并重解析，断言图同构
    let mut buf = Vec::new();
    TriGStarSerializer
        .serialize(&mut quads.clone().into_iter(), &mut buf)
        .expect("TriG 1.2 serialize must succeed");
    let reparsed: Vec<Quad> = TriGParser
        .parse(&buf)
        .collect::<Result<Vec<_>, _>>()
        .expect("TriG 1.2 reparse must succeed");

    let norm = |qs: &[Quad]| -> BTreeSet<String> {
        qs.iter()
            .map(|q| format!("{:?}|{:?}|{:?}|{:?}", q.g, q.s, q.p, q.o))
            .collect()
    };
    assert_eq!(norm(&quads), norm(&reparsed));

    // TOON 入口同构
    let toon_quads: Vec<Quad> = ToonParser
        .parse(yaml_doc.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("TOON must parse cleanly");
    assert_eq!(norm(&quads), norm(&toon_quads));

    // 格式注册映射
    assert_eq!(
        RdfFormat::from_content_type("application/yaml-ld+yaml"),
        Some(RdfFormat::YamlLd)
    );
    assert_eq!(
        RdfFormat::from_content_type("application/toon"),
        Some(RdfFormat::Toon)
    );
    assert_eq!(RdfFormat::from_extension("yamlld"), Some(RdfFormat::YamlLd));
    assert_eq!(RdfFormat::from_extension("toon"), Some(RdfFormat::Toon));
}

#[test]
fn yaml_ld_rejects_anchors_aliases_merge_keys_tags_tabs_and_deep_nesting() {
    let cases = [
        ("anchor", "a: &boom\n  x: 1\nb: *boom\n"),
        ("merge_key", "a:\n  <<: base\n"),
        ("explicit_tag", "a: !!python/object:os.system [echo]\n"),
        ("tab_indent", "a:\n\tb: 1\n"),
    ];
    for (name, payload) in cases {
        let res = YamlLdParser
            .parse(payload.as_bytes())
            .collect::<Result<Vec<_>, _>>();
        assert!(res.is_err(), "case '{name}' must fail closed");
    }

    // 65 层嵌套映射必须拒绝且不 panic
    let mut deep = String::new();
    for lvl in 0..66 {
        deep.push_str(&"  ".repeat(lvl));
        deep.push_str(&format!("k{lvl}:\n"));
    }
    deep.push_str(&"  ".repeat(66));
    deep.push_str("v: 1\n");
    let res = yaml_ld_to_json(&deep);
    assert!(res.is_err(), "nesting depth > 64 must be rejected");
}

#[test]
fn triple_term_export_fails_closed_for_jsonld_yamlld_toon_and_passes_trig_12() {
    let tt = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(NamedNode::new("https://example.org/a")),
        NamedNode::new("https://example.org/knows"),
        Term::NamedNode(NamedNode::new("https://example.org/secret")),
    )));
    let quad = Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/b1")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        tt,
    );

    let mut out = Vec::new();
    let err = JsonLdSerializer
        .serialize(&mut std::iter::once(quad.clone()), &mut out)
        .unwrap_err();
    assert!(
        matches!(err, RdfError::TripleTermFormatUnsupported(ref f) if f == "jsonld"),
        "expected TripleTermFormatUnsupported(jsonld), got {err:?}"
    );

    for fmt in ["jsonld", "yamlld", "toon"] {
        let e = ensure_no_triple_terms_for_format(std::slice::from_ref(&quad), fmt).unwrap_err();
        assert!(matches!(e, RdfError::TripleTermFormatUnsupported(ref f) if f == fmt));
    }

    let mut trig_buf = Vec::new();
    TriGStarSerializer
        .serialize(&mut std::iter::once(quad), &mut trig_buf)
        .expect("TriG 1.2 must serialize TripleTerm losslessly");
    assert!(String::from_utf8(trig_buf).unwrap().contains("<<("));
}

#[test]
fn carbon_guardrail1_yaml_ld_compact_json_multidoc_and_jsonld_reserved_predicate() {
    // 1. 合法紧凑 JSON (JSON 是 YAML 1.2 子集) 必须直接通过
    let compact_json =
        r#"{"@context":{"ex":"https://example.org/"},"@id":"ex:Alice","ex:name":"Lin"}"#;
    let quads: Vec<Quad> = YamlLdParser
        .parse(compact_json.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("compact valid JSON must parse cleanly via YamlLdParser");
    assert_eq!(quads.len(), 1);

    // 2. 多文档分隔符 --- 必须 Fail-Closed 拒绝
    let multi_doc = "a: 1\n---\nb: 2\n";
    assert!(
        yaml_ld_to_json(multi_doc).is_err(),
        "multi-document YAML stream must fail closed"
    );

    // 3. jsonld 序列化遇到保留谓词 @id 必须返回 Err 而非 panic
    let bad_quad = Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/s")),
        NamedNode::new("@id"),
        Term::NamedNode(NamedNode::new("https://example.org/o")),
    );
    let mut out = Vec::new();
    let res = JsonLdSerializer.serialize(&mut std::iter::once(bad_quad), &mut out);
    assert!(
        res.is_err(),
        "reserved @id predicate must return Err instead of panicking"
    );
}
