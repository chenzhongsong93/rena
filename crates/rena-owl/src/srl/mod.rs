//! SPARQL 1.2 RL（原 SHACL 1.2 Rules / SRL）模块（对齐 W3C sparql12-rl WD 2026-11-26）
//!
//! SPARQL 1.2 RL 的文本表层语法：`RULE { 头 } WHERE [GROUND] { 体 }` /
//! `IF [GROUND] ... THEN ...` 对偶 + GROUND/NOT [GROUND]/FILTER/SET/GROUP 体元素 +
//! RDF 1.2 reified/tt/注解全形态。
//! 文法单源 = W3C data-shapes `sparql-rl`（commit `b59a977a`，
//! 与 `tests/conformance/w3c-shacl12/VERSION.txt` 同钉）。
//!
//! 引擎接线：`RulesetSpec::SrlText` 臂由 engine.rs 消费本模块 `parse_ruleset` →
//! `resolve_imports`（IMPORTS 非空时）→ `check_wellformed` → `stratify_ruleset` →
//! 存储；物化期 `eval_ruleset_full`（须注入 `SrlFnEvaluator`，缺省 fail-closed）。

pub mod ast;
pub mod depgraph;
pub mod eval;
pub mod gate;
mod id_eval;
pub mod id_graph;
pub mod imports;
pub mod incremental;
mod lex;
mod parse;
pub mod proof;
pub mod static_meta;
pub mod wellformed;

pub use ast::{
    AggAssign, AggExpr, AnnPat, BodyBasicElt, BodyElt, DataTriple, Expr, ExprTripleTerm, GNode,
    GroupElt, Path, Pred, PredObjects, ReifiedNode, ReifierId, SrlBlock, SrlRule, SrlRuleSet,
    TmplTriple, TriplePat, TripleTermPat, Verb, RDF_TYPE,
};
pub use depgraph::{stratify_ruleset, Stratum};
pub use eval::{
    eval_ruleset, eval_ruleset_full, eval_ruleset_with_proofs, Solution, SrlFnEvaluator, SrlGraph,
    SrlRunStats, SrlTriple,
};
pub use gate::{compute_gate_srl12, Gate};
pub use id_eval::{
    eval_ruleset_on_native_snapshot, NativeSrlGraphScope, SrlNativeEvalOptions, SrlNativeEvalResult,
};
pub use id_graph::{IdTriple, SrlId, SrlIdGraph, SrlTermInterner, UNBOUND_ID};
pub use imports::{resolve_imports, SrlImportLimits, SrlImportResolver};
pub use incremental::{SrlDeltaOutcome, SrlIncrementalMode, SrlIncrementalSession};
pub use parse::parse_ruleset;
pub use proof::{
    build_proof_path, CompactDerivation, LazyFilterGuard, LazyNegGuard, SrlDerivationRecord,
    SrlEvalWithProofsResult, SrlGuardCheck, SrlNegativeGuard, SrlProofLimits, SrlProofNode,
    SrlProofStore,
};
pub use static_meta::{analyze_ruleset_static, IncrementalCapability, SrlStaticMeta};
pub use wellformed::check_wellformed;
