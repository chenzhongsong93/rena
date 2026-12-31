//! Issue `#195`（`RENA-STORAGE-I195-01`）`rena-rdf` 真流式行读取、分块 `bnode_session` 一致性与 `VERSION "1.2-basic"` 预检测试。

use rena_rdf::parser::{
    new_bnode_session,
    nquads::NQuadsParser,
    nquads_star::NQuadsStarParser,
    ntriples::NTriplesParser,
    ntriples_star::{prescan_version_basic_reader, NTriplesStarParser},
    trig::TriGStarParser,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::HashSet;
use std::io::BufReader;

#[test]
fn streaming_nt_and_nq_parse_chunked_cursor_without_loading_whole_input() {
    let nt = "\
# comment header\r\n\
<http://ex.org/s1> <http://ex.org/p> \"hello\" .\r\n\
_:same <http://ex.org/p> <http://ex.org/o1> .\n\
_:same <http://ex.org/p> <http://ex.org/o2> .\n";
    let r1 = NTriplesParser::parse_stream(BufReader::new(nt.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(r1.len(), 3);
    assert_eq!(r1[1].s, r1[2].s);
    assert!(matches!(&r1[1].s, Term::BlankNode(b) if b.starts_with("_:b") && b.ends_with("-same")));

    let nq = "\
<http://ex.org/s1> <http://ex.org/p> <http://ex.org/o1> <http://ex.org/g1> .\n\
<http://ex.org/s2> <http://ex.org/p> <http://ex.org/o2> .\n";
    let r2 = NQuadsParser::parse_stream(BufReader::new(nq.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(r2.len(), 2);
    assert_eq!(r2[0].g, Some(NamedNode::new("http://ex.org/g1")));
    assert_eq!(r2[1].g, None);
}

#[test]
fn parse_byte_chunk_preserves_single_file_bnode_unity_and_cross_file_isolation() {
    let file_a = "\
_:local <http://ex.org/p> <http://ex.org/v1> .\n\
<http://ex.org/x> <http://ex.org/p> <<( _:local <http://ex.org/q> \"ok\" )>> .\n";
    let split_at = file_a.find('\n').unwrap() + 1;
    let sess_a = new_bnode_session();
    let sess_b = new_bnode_session();
    assert_ne!(sess_a, sess_b);

    let mut q_a = Vec::new();
    NTriplesStarParser::parse_byte_chunk::<_, rena_rdf::RdfError>(
        &file_a.as_bytes()[..split_at],
        1,
        sess_a,
        false,
        |q| {
            q_a.push(q);
            Ok(())
        },
    )
    .unwrap();
    NTriplesStarParser::parse_byte_chunk::<_, rena_rdf::RdfError>(
        &file_a.as_bytes()[split_at..],
        2,
        sess_a,
        false,
        |q| {
            q_a.push(q);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(q_a.len(), 2);
    let s0 = q_a[0].s.clone();
    let Term::Triple(tt) = &q_a[1].o else {
        panic!("expected TripleTerm");
    };
    assert_eq!(
        tt.s.as_ref(),
        &s0,
        "同文件跨并发块相同 _:local 必须映为同一 bnode 且严禁双加前缀"
    );
    if let Term::BlankNode(ref lbl) = s0 {
        assert_eq!(lbl, &format!("_:b{sess_a}-local"));
    } else {
        panic!("expected BlankNode");
    }

    let mut q_b = Vec::new();
    NQuadsStarParser::parse_byte_chunk::<_, rena_rdf::RdfError>(
        file_a.as_bytes(),
        1,
        sess_b,
        false,
        |q| {
            q_b.push(q);
            Ok(())
        },
    )
    .unwrap();
    assert_ne!(q_b[0].s, s0, "跨文件同名 _:local 必须互相隔离");
}

#[test]
fn version_12_basic_trailing_directive_blocks_triple_terms_streaming_and_chunked() {
    let doc_trailing_basic = "\
<http://ex.org/s> <http://ex.org/p> <<( <http://ex.org/a> <http://ex.org/b> <http://ex.org/c> )>> .\n\
VERSION \"1.2-basic\"\n";
    let basic =
        prescan_version_basic_reader(BufReader::new(doc_trailing_basic.as_bytes())).unwrap();
    assert!(basic, "文档末尾 VERSION \"1.2-basic\" 预检必须生效");

    let mut dummy = Vec::<Quad>::new();
    let chunk_err: Result<(), rena_rdf::RdfError> = NTriplesStarParser::parse_byte_chunk(
        doc_trailing_basic.as_bytes(),
        1,
        new_bnode_session(),
        basic,
        |q| {
            dummy.push(q);
            Ok(())
        },
    );
    assert!(chunk_err.is_err());

    let stream_res: Result<Vec<_>, _> =
        NTriplesStarParser::parse_stream(BufReader::new(doc_trailing_basic.as_bytes())).collect();
    assert!(
        stream_res.is_err(),
        "单遍流式面对文末 VERSION \"1.2-basic\" 与前文 tripleTerm 亦须拒收"
    );

    let stream_nq: Result<Vec<_>, _> = NQuadsStarParser::parse_stream(BufReader::new(
        "VERSION \"1.2-basic\"\n<http://ex.org/s> <http://ex.org/p> <<( <http://ex.org/a> <http://ex.org/b> <http://ex.org/c> )>> <http://ex.org/g> .\n".as_bytes(),
    ))
    .collect();
    assert!(stream_nq.is_err());
}

#[test]
fn trig_star_reports_declared_empty_named_graphs() {
    let trig = "\
PREFIX : <http://ex.org/>\n\
:emptyGraph {}\n\
GRAPH :nonEmpty { :s :p :o }\n";
    let (declared, quads_res) = TriGStarParser::parse_with_declared_graphs(trig.as_bytes(), None);
    let quads: Vec<Quad> = quads_res.into_iter().collect::<Result<_, _>>().unwrap();
    assert_eq!(quads.len(), 1);
    let names: HashSet<&str> = declared.iter().map(|g| g.0.as_str()).collect();
    assert!(names.contains("http://ex.org/emptyGraph"));
    assert!(names.contains("http://ex.org/nonEmpty"));
}
