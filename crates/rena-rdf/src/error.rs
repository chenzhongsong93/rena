//! rena-rdf 错误类型（thiserror，不变量 8）

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RdfError {
    #[error("parse error at line {line}, col {col}: {kind}")]
    Parse {
        line: usize,
        col: usize,
        kind: String,
    },
    #[error("encode error: {0}")]
    Encode(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("serialize error: {0}")]
    Serialize(String),
    #[error("triple term is not supported by RDF format '{0}' (use TriG/Turtle/N-Quads 1.2)")]
    TripleTermFormatUnsupported(String),
    #[error("dictionary miss for hash {0}")]
    DictMiss(u128),
}
