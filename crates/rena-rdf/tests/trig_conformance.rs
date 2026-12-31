//! Release regression using the pinned W3C TriG corpus, without runner exemptions.
use rena_rdf::parser::{nquads::NQuadsParser, trig::TriGParser, RdfParser};
use rena_rdf::term::Term;

const LF_ACTION: &[u8] =
    include_bytes!("../../../tests/conformance/w3c/trig/literal_with_LINE_FEED.trig");
const LF_RESULT: &[u8] =
    include_bytes!("../../../tests/conformance/w3c/trig/literal_with_LINE_FEED.nq");
const BAD09: &[u8] = include_bytes!("../../../tests/conformance/w3c/trig/trig-graph-bad-09.trig");

// 覆盖:测试设计§2.1 RDF-009 / 0.3.1 TriG conformance 回归（原始 LF lexical + 图身份）
#[test]
fn vendored_literal_line_feed_matches_exact_result() {
    let actual = TriGParser
        .parse(LF_ACTION)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let expected = NQuadsParser
        .parse(LF_RESULT)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        actual, expected,
        "vendored source bytes must preserve the exact LF lexical value"
    );
    assert_eq!(actual.len(), 2);
    for quad in &actual {
        let Term::Literal(literal) = &quad.o else {
            panic!("expected literal")
        };
        assert_eq!(literal.lexical, "\n");
    }
}

// 覆盖:测试设计§2.1 RDF-009 / 0.3.1 TriG conformance 回归（原始 graph bad09）
#[test]
fn vendored_graph_bad09_is_rejected() {
    assert!(TriGParser
        .parse(BAD09)
        .collect::<Result<Vec<_>, _>>()
        .is_err());
}

// 覆盖:测试设计§2.1 RDF-009 / 0.3.1 TriG conformance 回归（原始 CR/LF/CRLF 不归一化）
#[test]
fn long_literal_preserves_each_source_line_ending() {
    for lexical in ["\n", "\r", "\r\n"] {
        let src = format!("{{ <urn:s> <urn:p> '''{lexical}''' }}");
        let actual = TriGParser
            .parse(src.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let Term::Literal(literal) = &actual[0].o else {
            panic!("expected literal")
        };
        assert_eq!(literal.lexical, lexical);
    }
}

// 覆盖:测试设计§2.1 RDF-009 / 0.3.1 TriG conformance 回归（graph delimiter/directive）
#[test]
fn graph_requires_separators_and_top_level_directives() {
    for label in ["", "<urn:g>"] {
        for body in [
            "<urn:s> <urn:p> <urn:o>",
            "<urn:s> <urn:p> <urn:o> . <urn:t> <urn:p> <urn:o>",
        ] {
            let src = format!("{label} {{ {body} }}");
            assert!(
                TriGParser
                    .parse(src.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .is_ok(),
                "{src}"
            );
        }
        for body in [
            "<urn:s> <urn:p> <urn:o> <urn:t> <urn:p> <urn:o>",
            "PREFIX x: <urn:x:> x:s x:p x:o .",
            "BASE <http://example/> <s> <p> <o> .",
            "@prefix x: <urn:x:> . x:s x:p x:o .",
            "@base <http://example/> . <s> <p> <o> .",
        ] {
            let src = format!("{label} {{ {body} }}");
            assert!(
                TriGParser
                    .parse(src.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .is_err(),
                "{src}"
            );
        }
    }
}
