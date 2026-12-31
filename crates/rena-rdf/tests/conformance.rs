//! W3C RDF 解析 conformance 子集（路线图 P0 验收第 4 条 / 测试设计 §5.3 过渡形态）。
//!
//! 消费仓根 `tests/conformance/` 手工选取的正语法子集夹具（钉版本全量 W3C 套件留 P1），
//! 断言 quad 数 + 全部解析成功，防止"夹具在、无人跑"的空心验收。
//! `examples/novel.ttl` 一并纳入（README 快速开始样例，防漂移）。

use rena_rdf::parser::{ntriples::NTriplesParser, turtle::TurtleParser, RdfParser};

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

// 覆盖:路线图 P0 验收 4 / 测试设计§5.3
#[test]
fn conformance_ntriples_positive_subset() {
    let path = workspace_root().join("tests/conformance/ntriples/positive-subset.nt");
    let src = std::fs::read(&path).unwrap();
    let quads: Vec<_> = NTriplesParser
        .parse(src.as_slice())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 7, "ntriples positive-subset quad 数漂移");
}

// 覆盖:路线图 P0 验收 4 / 测试设计§5.3
#[test]
fn conformance_turtle_positive_subset() {
    let path = workspace_root().join("tests/conformance/turtle/positive-subset.ttl");
    let src = std::fs::read(&path).unwrap();
    let quads: Vec<_> = TurtleParser
        .parse(src.as_slice())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 8, "turtle positive-subset quad 数漂移");
}

// 覆盖:README 快速开始样例防漂移
#[test]
fn conformance_example_novel_ttl() {
    let path = workspace_root().join("examples/novel.ttl");
    let src = std::fs::read(&path).unwrap();
    let quads: Vec<_> = TurtleParser
        .parse(src.as_slice())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(quads.len(), 9, "examples/novel.ttl quad 数漂移");
}
