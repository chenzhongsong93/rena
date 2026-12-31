//! rena-rdf — RDF 1.2 数据模型与解析/序列化（P1 批 C 完成态）
//!
//! - 数据模型：Term（含 Triple 预留变体）/Quad + EncodedTerm 40B + TermId 字典
//! - 解析器：N-Triples/N-Quads/Turtle/TriG/JSON-LD/RDF/XML/RDFa（RdfParser trait）
//!   + Turtle-star/NT-star（triple term 通路）
//! - 序列化器：七格式 + star（RdfSerializer trait）
//! - conformance：tests/conformance/w3c 钉版本 W3C 套件，报告见 docs/ledger/conformance-rdf-1.1.md
//! - triple term 物理存储衔接契约：见 triple_term.rs 模块文档（批 A 消费）

pub mod datetime;
pub mod dict;
pub mod encoded;
pub mod error;
pub mod inline_term;
pub mod parser;
pub mod serializer;
pub mod term;
pub mod triple_term;
pub mod value_cmp;
/// 多模态词汇（批 CE Wave 2b，P3 #14）——`mm:` 命名空间常量单源
pub mod vocab_mm;

pub use dict::TermDictionary;
pub use encoded::EncodedTerm;
pub use error::RdfError;
pub use term::{Literal, NamedNode, Quad, Term};
pub use triple_term::TripleTerm;
