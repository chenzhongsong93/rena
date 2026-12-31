//! 覆盖: 0.3.1 dataset transport 设计 §6/7，ISSUE-RENA-005。
use rena_rdf::serializer::{
    canonical::write_term_canonical, nquads::NQuadsSerializer, ntriples::NTriplesSerializer,
    trig::TriGSerializer, turtle::TurtleSerializer, turtle_star::TurtleStarSerializer,
    RdfSerializer,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rio_api::parser::{QuadsParser, TriplesParser};

fn quad(label: &str, graph: Option<&str>) -> Quad {
    Quad {
        g: graph.map(NamedNode::new),
        s: Term::BlankNode(label.into()),
        p: NamedNode::new("http://example.org/p"),
        o: Term::BlankNode(label.into()),
    }
}

fn bytes(s: &dyn RdfSerializer, quads: Vec<Quad>) -> Result<Vec<u8>, rena_rdf::RdfError> {
    let mut output = Vec::new();
    s.serialize(&mut quads.into_iter(), &mut output)?;
    Ok(output)
}

#[test]
fn blank_prefix_and_unicode_roundtrip_with_independent_parser() {
    let labels = [
        "b0",
        "_:b0",
        "节点",
        "éclair",
        "0start",
        "a.b",
        "a\u{301}",
        "\u{10000}name",
    ];
    for label in labels {
        for serializer in [
            &NTriplesSerializer as &dyn RdfSerializer,
            &TurtleSerializer,
            &TurtleStarSerializer,
        ] {
            let output = bytes(serializer, vec![quad(label, None)]).unwrap();
            let expected = format!("_:{}", label.strip_prefix("_:").unwrap_or(label));
            assert!(std::str::from_utf8(&output).unwrap().starts_with(&expected));
            let mut count = 0;
            rio_turtle::NTriplesParser::new(output.as_slice())
                .parse_all(&mut |triple| {
                    assert_eq!(triple.subject.to_string(), expected);
                    assert_eq!(triple.object.to_string(), expected);
                    count += 1;
                    Ok::<_, rio_turtle::TurtleError>(())
                })
                .unwrap();
            assert_eq!(count, 1);
        }
    }
}

#[test]
fn illegal_blank_labels_are_rejected_in_subject_and_object() {
    let serializers: [&dyn RdfSerializer; 5] = [
        &NTriplesSerializer,
        &NQuadsSerializer,
        &TurtleSerializer,
        &TriGSerializer,
        &TurtleStarSerializer,
    ];
    for label in [
        "",
        "_:",
        "_:_:b0",
        "a b",
        "a\nb",
        "a.",
        ".a",
        "-a",
        "a/b",
        "a:b",
        "\u{301}a",
        "\u{00d7}a",
        "a\u{7f}",
        "a\u{e000}",
    ] {
        for serializer in serializers {
            for subject in [true, false] {
                let mut q = quad("valid", None);
                if subject {
                    q.s = Term::BlankNode(label.into());
                } else {
                    q.o = Term::BlankNode(label.into());
                }
                assert!(bytes(serializer, vec![q]).is_err(), "accepted {label:?}");
            }
        }
        assert!(write_term_canonical(&Term::BlankNode(label.into()), &mut Vec::new()).is_err());
    }
}

#[test]
fn blank_identity_is_shared_across_three_graphs_in_external_parsers() {
    let quads = vec![
        quad("shared", None),
        quad("shared", Some("http://example.org/a")),
        quad("shared", Some("http://example.org/b")),
    ];
    for serializer in [&NQuadsSerializer as &dyn RdfSerializer, &TriGSerializer] {
        let output = bytes(serializer, quads.clone()).unwrap();
        let mut identities = Vec::new();
        let mut consume = |quad: rio_api::model::Quad<'_>| {
            identities.push((
                quad.subject.to_string(),
                quad.object.to_string(),
                quad.graph_name.map(|g| g.to_string()),
            ));
            Ok::<_, rio_turtle::TurtleError>(())
        };
        if serializer.format() == rena_rdf::parser::RdfFormat::NQuads {
            rio_turtle::NQuadsParser::new(output.as_slice())
                .parse_all(&mut consume)
                .unwrap();
        } else {
            rio_turtle::TriGParser::new(output.as_slice(), None)
                .parse_all(&mut consume)
                .unwrap();
        }
        assert_eq!(identities.len(), 3);
        assert!(identities
            .iter()
            .all(|(s, o, _)| s == "_:shared" && o == "_:shared"));
        assert_eq!(identities.iter().filter(|(_, _, g)| g.is_none()).count(), 1);
        assert_eq!(identities.iter().filter(|(_, _, g)| g.is_some()).count(), 2);
    }
}

#[test]
fn canonical_consumer_uses_the_shared_blank_encoding() {
    let mut output = Vec::new();
    write_term_canonical(&Term::BlankNode("节点".into()), &mut output).unwrap();
    assert_eq!(output, "_:节点".as_bytes());
}

#[test]
fn star_nested_blank_tokens_are_normalized_and_validated() {
    use rena_rdf::triple_term::TripleTerm;
    let nested = |label: &str| {
        Term::Triple(std::sync::Arc::new(TripleTerm::new(
            Term::BlankNode(label.into()),
            NamedNode::new("http://example.org/inner"),
            Term::BlankNode("outer".into()),
        )))
    };
    let mut q = quad("outer", None);
    q.o = nested("inner");
    let output = bytes(&TurtleStarSerializer, vec![q.clone()]).unwrap();
    assert_eq!(
        std::str::from_utf8(&output).unwrap(),
        "_:outer <http://example.org/p> <<( _:inner <http://example.org/inner> _:outer )>> .\n"
    );
    let mut canonical = Vec::new();
    write_term_canonical(&q.o, &mut canonical).unwrap();
    assert_eq!(
        canonical,
        b"<<( _:inner <http://example.org/inner> _:outer )>>"
    );
    q.o = nested("invalid label");
    assert!(bytes(&TurtleStarSerializer, vec![q.clone()]).is_err());
    assert!(write_term_canonical(&q.o, &mut Vec::new()).is_err());
}

#[cfg(feature = "format-jsonld")]
#[test]
fn jsonld_blank_ids_normalize_and_parse_without_losing_identity() {
    use rena_rdf::parser::{jsonld::JsonLdParser, RdfParser};
    use rena_rdf::serializer::jsonld::JsonLdSerializer;
    let output = bytes(
        &JsonLdSerializer,
        vec![
            quad("shared", None),
            quad("shared", Some("http://example.org/a")),
        ],
    )
    .unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let nodes = doc["@graph"].as_array().unwrap();
    assert_eq!(nodes[0]["@id"], "_:shared");
    assert_eq!(nodes[0]["http://example.org/p"][0]["@id"], "_:shared");
    let back: Vec<_> = JsonLdParser
        .parse(&output)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(back.len(), 2);
    assert!(matches!(back[0].s, Term::BlankNode(_)));
    assert!(back.iter().all(|q| q.s == back[0].s && q.o == back[0].s));
    assert!(bytes(&JsonLdSerializer, vec![quad("bad label", None)]).is_err());
    let mut q = quad("valid", None);
    q.o = Term::BlankNode("bad label".into());
    assert!(bytes(&JsonLdSerializer, vec![q]).is_err());
}

#[test]
fn distinct_raw_and_prefixed_blank_identities_cannot_collide() {
    let serializers: [&dyn RdfSerializer; 5] = [
        &NTriplesSerializer,
        &NQuadsSerializer,
        &TurtleSerializer,
        &TriGSerializer,
        &TurtleStarSerializer,
    ];
    let separate_quads = vec![quad("b", None), quad("_:b", None)];
    for serializer in serializers {
        assert!(
            bytes(serializer, separate_quads.clone()).is_err(),
            "distinct blank nodes were merged"
        );
        let mut q = quad("b", None);
        q.o = Term::BlankNode("_:b".into());
        assert!(bytes(serializer, vec![q]).is_err());
    }
    let graph_collision = vec![quad("b", None), quad("_:b", Some("http://example.org/a"))];
    assert!(bytes(&NQuadsSerializer, graph_collision.clone()).is_err());
    assert!(bytes(&TriGSerializer, graph_collision.clone()).is_err());
    assert!(rena_rdf::serializer::canonical::write_quads_canonical(
        graph_collision.iter(),
        &mut Vec::new()
    )
    .is_err());
    #[cfg(feature = "format-jsonld")]
    assert!(bytes(
        &rena_rdf::serializer::jsonld::JsonLdSerializer,
        graph_collision
    )
    .is_err());
}

#[test]
fn canonical_convenience_rejects_invalid_labels_without_panicking() {
    use rena_rdf::serializer::canonical::quads_to_canonical_string;
    for quads in [
        vec![quad("bad label", None)],
        vec![quad("b", None), quad("_:b", None)],
    ] {
        let result = std::panic::catch_unwind(|| quads_to_canonical_string(&quads));
        assert!(result.is_ok(), "canonical convenience must not panic");
        assert!(result.unwrap().is_err());
    }
    assert!(quads_to_canonical_string(&[quad("valid", None)]).is_ok());
}

#[test]
fn nested_star_collision_is_rejected_by_shared_and_canonical_writers() {
    use rena_rdf::triple_term::TripleTerm;
    let mut q = quad("b", None);
    q.o = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::BlankNode("_:b".into()),
        NamedNode::new("http://example.org/p"),
        Term::BlankNode("b".into()),
    )));
    assert!(bytes(&TurtleStarSerializer, vec![q.clone()]).is_err());
    assert!(write_term_canonical(&q.o, &mut Vec::new()).is_err());
}

#[test]
fn nt_star_and_trig_star_blank_token_normalization_and_collision_isolation() {
    use rena_rdf::parser::{ntriples_star::NTriplesStarParser, trig::TriGStarParser, RdfParser};
    use rena_rdf::serializer::{NTriplesStarSerializer, TriGStarSerializer};
    use rena_rdf::triple_term::TripleTerm;

    // 1. 合法嵌套 bnode（默认图 + 命名图 + tripleTerm 内部）规范化 + 解析会话作用域隔离
    let tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::BlankNode("shared".into()),
        NamedNode::new("http://example.org/p2"),
        Term::BlankNode("_:leaf".into()),
    )));
    let nt_quads = vec![
        Quad {
            g: None,
            s: Term::BlankNode("shared".into()),
            p: NamedNode::new("http://example.org/p1"),
            o: tt.clone(),
        },
        Quad {
            g: None,
            s: Term::BlankNode("_:leaf".into()),
            p: NamedNode::new("http://example.org/tag"),
            o: Term::NamedNode(NamedNode::new("http://example.org/ok")),
        },
    ];
    let nt_bytes = bytes(&NTriplesStarSerializer, nt_quads).unwrap();
    let p1: Vec<Quad> = NTriplesStarParser
        .parse(&nt_bytes)
        .collect::<Result<_, _>>()
        .unwrap();
    let p2: Vec<Quad> = NTriplesStarParser
        .parse(&nt_bytes)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(p1.len(), 2);
    // 同一文档内 _:leaf 在 tripleTerm 与外层主语同源；两次独立解析的 bnode 会话彼此隔离
    let Term::Triple(ref p1_tt) = p1[0].o else {
        panic!("expected triple term");
    };
    assert_eq!(p1_tt.s(), &p1[0].s);
    assert_eq!(p1_tt.o(), &p1[1].s);
    assert_ne!(p1[0].s, p2[0].s);

    // 2. TriGStarSerializer 跨图共享同一 blank node + 碰撞拒绝
    let trig_quads = vec![
        Quad {
            g: None,
            s: Term::BlankNode("shared".into()),
            p: NamedNode::new("http://example.org/p"),
            o: tt,
        },
        Quad {
            g: Some(NamedNode::new("http://example.org/g1")),
            s: Term::BlankNode("shared".into()),
            p: NamedNode::new("http://example.org/p2"),
            o: Term::BlankNode("_:leaf".into()),
        },
    ];
    let trig_bytes = bytes(&TriGStarSerializer, trig_quads).unwrap();
    let tg1: Vec<Quad> = TriGStarParser
        .parse(&trig_bytes)
        .collect::<Result<_, _>>()
        .unwrap();
    let tg2: Vec<Quad> = TriGStarParser
        .parse(&trig_bytes)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tg1[0].s, tg1[1].s); // 同一 TriG 文档内跨图共享 bnode
    assert_ne!(tg1[0].s, tg2[0].s); // 跨解析会话 bnode 不撞名

    // 3. raw "b" 与 "_:b" 冲突（含跨越命名图与嵌套 triple term）必须拒收
    let collision = vec![
        quad("b", None),
        Quad {
            g: Some(NamedNode::new("http://example.org/g1")),
            s: Term::NamedNode(NamedNode::new("http://example.org/s")),
            p: NamedNode::new("http://example.org/p"),
            o: Term::Triple(std::sync::Arc::new(TripleTerm::new(
                Term::BlankNode("_:b".into()),
                NamedNode::new("http://example.org/inner"),
                Term::NamedNode(NamedNode::new("http://example.org/v")),
            ))),
        },
    ];
    assert!(bytes(&TriGStarSerializer, collision.clone()).is_err());
    let nt_collision: Vec<Quad> = collision
        .into_iter()
        .map(|mut q| {
            q.g = None;
            q
        })
        .collect();
    assert!(bytes(&NTriplesStarSerializer, nt_collision).is_err());
}
