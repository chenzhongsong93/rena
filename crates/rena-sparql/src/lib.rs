//! rena-sparql — SPARQL 1.1 查询引擎（P0：SELECT 最小 BGP + sparql-results+json）
//!
//! 模块树（功能详细设计 §3.2）：parser（解析）→ ast（AST）→ exec（BGP 执行器）→ results（序列化）。
//! P0 边界：OPTIONAL/FILTER/UNION/聚合/变量谓语/Update → `QueryError::Unsupported`。

pub mod algebra;
pub mod ast;
pub mod crypto;
pub mod error;
pub mod exec;
pub mod optimize;
pub mod parser;
pub mod results;
pub mod results_bin;
pub mod update;
pub mod update_atomic;
/// W3C SPARQL 1.1 套件 runner 基座（批 D T9：manifest 解析 + 分类 + 结果比较 + 豁免台账）
pub mod w3c;

pub use error::QueryError;
pub use parser::{
    parse_query, parse_query_with_version, parse_select, parse_update, parse_update_strict,
    parse_update_strict_with_version, parse_update_with_version, parse_version_label,
    SparqlVersionProfile,
};
pub use update::{
    apply_protocol_using, execute_update, execute_update_with_protocol,
    execute_update_with_protocol_and_hook,
};

#[path = "admitted_ast81_candidate.rs"]
pub mod admitted_ast81_candidate;
#[path = "admitted_expr_semantics87_candidate.rs"]
pub mod admitted_expr_semantics87_candidate;
#[path = "admitted_numeric87_candidate.rs"]
pub mod admitted_numeric87_candidate;
#[path = "admitted_parser81_candidate.rs"]
mod admitted_parser81_candidate;
#[path = "admitted_semantic_eq81_candidate.rs"]
pub mod admitted_semantic_eq81_candidate;
#[path = "admitted_term81_candidate.rs"]
pub mod admitted_term81_candidate;
#[path = "parse_admission81_candidate.rs"]
pub mod parse_admission81_candidate;
pub use admitted_ast81_candidate::Query as AdmittedQuery;
pub use admitted_parser81_candidate::{
    parse_query_admitted_on, parse_query_admitted_on_with_version,
};
pub use parse_admission81_candidate::{ParseAdmission, ParseFailure, ParseResult};
