//! rena-owl — RDFS/OWL RL 推理引擎（批 G T1：规则 AST + stratification）
//!
//! 范围（详设 §3.4 / 路线图验收 7）：规则 AST + 注册期 stratification（不可分层=注册拒绝）
//! + 半朴素前向链物化 + OWL RL 78 条内嵌规则库 + RDFS 门面 + Eager/Lazy 物化接线。
//!
//! 依赖方向：rena-owl → rena-rdf / rena-storage（架构 §5.1）；不得依赖 rena-sparql。

pub mod ec;
pub mod engine;
pub mod error;
mod id_engine;
pub mod id_fact_store;
pub mod manchester;
pub mod materialization;
pub mod owl_rl;
#[cfg(feature = "format-owlxml")]
pub mod owlxml;
pub mod profiles;
pub mod provenance;
pub mod ql_rewrite;
pub mod rdfs;
pub mod rule;
pub mod srl;
pub mod stratify;
