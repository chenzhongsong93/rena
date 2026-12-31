//! rena-shacl — SHACL Core 校验引擎（批 F）
//!
//! 范围：SHACL Core【v1】（详设 §3.3 F-SHC-1）；SHACL-SPARQL/SHACL-AF/1.2 Rules 执行【v2】
//! （ADR-F4 未知组件忽略 WARN 通道 / ADR-012）。红线：仅依赖 rena-rdf + rena-storage——SHACL-SPARQL 求值经 `sparql_eval::SparqlEvaluator` 委托注入（批 N T1，ADR-N1：F-SHC-2 落地，lib 依赖图不变）。

pub mod constraint;
pub mod engine;
pub mod error;
pub mod fnexpr;
pub mod incremental;
pub mod nodeexpr;
pub mod report;
pub mod rule;
pub mod rule_eval;
pub mod shape;
pub mod sparql_eval;
pub mod w3c;
