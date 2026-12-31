//! Issue `#214`：`nt_fast` 零拷贝 SWAR 解析器与 `encode_literal_borrowed` 全量等价性测试。

use rena_rdf::encoded::{
    frame_text, tenant_salt, write_literal_frame_text_into, EncodedTerm, TAG_LITERAL_HASH,
    TAG_LITERAL_INLINE,
};
use rena_rdf::parser::nquads_star::NQuadsStarParser;
use rena_rdf::parser::nt_fast::{
    count_newlines_swar, find_byte_swar, parse_star_byte_chunk_borrowed, BorrowedQuad, BorrowedTerm,
};
use rena_rdf::parser::ntriples_star::NTriplesStarParser;
use rena_rdf::parser::write_scoped_bnode_label;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};

fn borrowed_to_quad(bq: BorrowedQuad<'_>, session: u64) -> Quad {
    let conv = |t: BorrowedTerm<'_>| match t {
        BorrowedTerm::NamedNode(iri) => Term::NamedNode(NamedNode(iri.to_owned())),
        BorrowedTerm::BlankNode(raw) => {
            let mut s = String::new();
            write_scoped_bnode_label(&mut s, session, raw);
            Term::BlankNode(s)
        }
        BorrowedTerm::Literal {
            lexical,
            datatype,
            lang,
        } => Term::Literal(Literal {
            lexical: lexical.to_owned(),
            datatype: datatype.map(|d| NamedNode(d.to_owned())),
            lang: lang.map(str::to_owned),
            dir: None,
        }),
    };
    Quad {
        g: bq.g.map(|iri| NamedNode(iri.to_owned())),
        s: conv(bq.s),
        p: NamedNode(bq.p.to_owned()),
        o: conv(bq.o),
    }
}

#[test]
fn swar_helpers_match_std_across_alignments() {
    let base = "0123456789abcdef\nghi\njklm\n";
    for start in 0..base.len() {
        for end in start..=base.len() {
            let s = &base.as_bytes()[start..end];
            assert_eq!(find_byte_swar(s, b'\n'), s.iter().position(|&b| b == b'\n'));
            assert_eq!(find_byte_swar(s, b'z'), s.iter().position(|&b| b == b'z'));
            assert_eq!(
                count_newlines_swar(s),
                s.iter().filter(|&&b| b == b'\n').count()
            );
        }
    }
}

#[test]
fn borrowed_nt_nq_parity_with_legacy_parser() {
    let session = 42u64;
    let corpus = concat!(
        "\n",
        "   # leading comment\r\n",
        "\u{000C}# formfeed comment\n",
        "<http://ex/s1> <http://ex/p1> <http://ex/o1> .\n",
        "<http://ex/s1> <http://ex/p2> \"hello world\" .\n",
        "<http://ex/s1> <http://ex/p3> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
        "<http://ex/s1> <http://ex/p4> \"norm\"^^<http://www.w3.org/2001/XMLSchema#string> .\n",
        "<http://ex/s1> <http://ex/p5> \"bonjour\"@fr-CA .\n",
        "<http://ex/s1> <http://ex/p6> \"dir\"@en--ltr .\n",
        "<http://ex/s1> <http://ex/p7> \"dir\"@ar--rtl .\n",
        "<http://ex/s1> <http://ex/p8> \"esc\\nline\\\"#notcomment\" .\n",
        "<http://ex/s1> <http://ex/p9> \"ws\" @en .\n",
        "<http://ex/s1> <http://ex/p10> \"ws\" ^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
        "<http://ex/s1> <http://ex/p11> \"ws\" ^^ <http://www.w3.org/2001/XMLSchema#integer> .\n",
        "_:b1.2 <http://ex/p12> _:b_3 .\n",
        "_:裴澈 <http://ex/p13> <http://ex/裴澈> .\n",
        "<http://ex/s1> <http://ex/p14> \"comment\" . # trailing comment\n",
        "<http://ex/s1> <http://ex/p15> <<(<http://ex/a> <http://ex/b> <http://ex/c>)>> .\n",
    );

    let mut legacy = Vec::new();
    NTriplesStarParser::parse_byte_chunk::<_, rena_rdf::error::RdfError>(
        corpus.as_bytes(),
        1,
        session,
        false,
        |q| {
            legacy.push(q);
            Ok(())
        },
    )
    .unwrap();

    let fast = std::cell::RefCell::new(Vec::new());
    let mut borrowed_hits = 0usize;
    let mut owned_hits = 0usize;
    let mut versions = Vec::new();
    parse_star_byte_chunk_borrowed::<_, _, _, rena_rdf::error::RdfError>(
        corpus.as_bytes(),
        1,
        false,
        session,
        false,
        |ln, is_basic| {
            versions.push((ln, is_basic));
            Ok(())
        },
        |bq| {
            borrowed_hits += 1;
            fast.borrow_mut().push(borrowed_to_quad(bq, session));
            Ok(())
        },
        |q| {
            owned_hits += 1;
            fast.borrow_mut().push(q);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(fast.into_inner(), legacy);
    assert!(versions.is_empty());
    assert!(
        borrowed_hits >= 7,
        "expected fast path hits: {borrowed_hits}"
    );
    assert!(owned_hits >= 7, "expected fallback hits: {owned_hits}");

    // N-Quads 图名 + VERSION 回调不就地改写 version_basic
    let nq = concat!(
        "VERSION \"1.2-basic\"\n",
        "<http://ex/s> <http://ex/p> <http://ex/o> <http://ex/g> .\n",
        "<http://ex/s> <http://ex/p> <<(<http://ex/a> <http://ex/b> <http://ex/c>)>> <http://ex/g> .\n",
        "VERSION \"1.2\"\n",
    );
    let mut nq_legacy = Vec::new();
    NQuadsStarParser::parse_byte_chunk::<_, rena_rdf::error::RdfError>(
        nq.as_bytes(),
        1,
        session,
        false,
        |q| {
            nq_legacy.push(q);
            Ok(())
        },
    )
    .unwrap();
    let nq_fast = std::cell::RefCell::new(Vec::new());
    let mut nq_versions = Vec::new();
    parse_star_byte_chunk_borrowed::<_, _, _, rena_rdf::error::RdfError>(
        nq.as_bytes(),
        1,
        true,
        session,
        false,
        |ln, is_basic| {
            nq_versions.push((ln, is_basic));
            Ok(())
        },
        |bq| {
            nq_fast.borrow_mut().push(borrowed_to_quad(bq, session));
            Ok(())
        },
        |q| {
            nq_fast.borrow_mut().push(q);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(nq_versions, vec![(1, true), (4, false)]);
    assert_eq!(nq_fast.into_inner(), nq_legacy);
}

#[test]
fn borrowed_rejects_invalid_utf8_and_bad_lang_with_exact_line_col() {
    let bad_utf8 = b"<http://ex/s> <http://ex/p> <http://ex/o> .\n\xFF\xFE\n";
    let mut legacy_err = None;
    let _ = NTriplesStarParser::parse_byte_chunk::<_, rena_rdf::error::RdfError>(
        bad_utf8,
        10,
        1,
        false,
        |_| Ok(()),
    )
    .map_err(|e| legacy_err = Some(format!("{e}")));
    let mut fast_err = None;
    let _ = parse_star_byte_chunk_borrowed::<_, _, _, rena_rdf::error::RdfError>(
        bad_utf8,
        10,
        false,
        1,
        false,
        |_, _| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
    )
    .map_err(|e| fast_err = Some(format!("{e}")));
    assert_eq!(fast_err, legacy_err);

    for bad_line in [
        "<http://ex/s> <http://ex/p> \"x\"@abcdefghi .\n",
        "<http://ex/s> <http://ex/p> \"x\"^^<http://www.w3.org/1999/02/22-rdf-syntax-ns#langString> .\n",
        "<http://ex/s> <http://ex/p> \"x\"^^<http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString> .\n",
        "<rel> <http://ex/p> <http://ex/o> .\n",
        "<http://ex/s> <http://ex/p> \"x\"@en--BAD .\n",
        "<http://ex/s> <http://ex/p> \"x\" trailing .\n",
        "VERSION \"9.9\"\n",
    ] {
        let r = parse_star_byte_chunk_borrowed::<_, _, _, rena_rdf::error::RdfError>(
            bad_line.as_bytes(),
            1,
            false,
            1,
            false,
            |_, _| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
        );
        assert!(r.is_err(), "expected error for: {bad_line}");
    }
}

#[test]
fn borrowed_literal_encoder_matches_term_encoder() {
    let salt = tenant_salt(7);
    let mut scratch = String::new();
    let cases = [
        ("hello", None, None, None),
        (
            "hello",
            Some("http://www.w3.org/2001/XMLSchema#string"),
            None,
            None,
        ),
        ("a\0b", None, None, None),
        ("0123456789012345678901", None, None, None),
        ("01234567890123456789012", None, None, None),
        (
            "42",
            Some("http://www.w3.org/2001/XMLSchema#integer"),
            None,
            None,
        ),
        ("bonjour", None, Some("fr"), None),
        ("salam", None, Some("ar"), Some(BaseDir::Rtl)),
    ];
    for v7 in [false, true] {
        for (lex, dt, lang, dir) in cases {
            let term = Term::Literal(Literal {
                lexical: lex.to_owned(),
                datatype: dt.map(|s| NamedNode(s.to_owned())),
                lang: lang.map(str::to_owned),
                dir,
            });
            let expected = EncodedTerm::encode_for_format(&term, &salt, v7).unwrap();
            let got =
                EncodedTerm::encode_literal_borrowed(lex, dt, lang, dir, &salt, v7, &mut scratch)
                    .unwrap();
            assert_eq!(
                got.to_bytes(),
                expected.to_bytes(),
                "v7={v7} case=({lex:?},{dt:?})"
            );
            write_literal_frame_text_into(&mut scratch, lex, dt, lang, dir);
            assert_eq!(scratch, frame_text(&term));
            if v7 && lex.contains('\0') {
                assert_eq!(got.tag(), TAG_LITERAL_HASH);
            } else if lex == "hello" {
                assert_eq!(got.tag(), TAG_LITERAL_INLINE);
            }
        }
    }
}

#[test]
fn count_newlines_swar_no_cross_byte_borrow() {
    use rena_rdf::parser::nt_fast::count_newlines_swar;
    let base_cases: &[&[u8]] = &[
        b"",
        b"\n",
        b"\n\x0b",
        b"\n\x0b\x0b",
        b"\x0b\n\x0b\n\x0b\n\x0b\n",
        b"\n\x0b\x0c\x00\x7f\x80\xff\n",
        b"\x00\x0a\x0b\x0a\x7f\x80\xfe\xff",
        b"\x0a\x0a\x0a\x0a\x0a\x0a\x0a\x0a",
        b"line1\nline2\r\nline3\x0b\x0b\nend",
    ];
    for case in base_cases {
        for pad in 0..8usize {
            let mut buf = vec![b'a'; pad];
            buf.extend_from_slice(case);
            buf.extend(std::iter::repeat_n(b'z', pad));
            let expected = buf.iter().filter(|&&b| b == b'\n').count();
            assert_eq!(
                count_newlines_swar(&buf),
                expected,
                "pad={pad} case={case:?}"
            );
        }
    }
}
