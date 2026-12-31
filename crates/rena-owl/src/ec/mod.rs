//! Event Calculus 区间物化引擎（批 BS，ADR-BS1~BS6；P2 路线图 #14 Event 面核心）。
//!
//! 设计 spec：`specs/2026-09-02-batchbs-p2-closure-design/spec.md` §2
//! （全部设计决策已定——v2 = 经典 EC：fluent 独立区间 + initially 虚拟事件；
//! weak/strong initiates/declipped 归 v3，ADR-BS5）。
//!
//! 模块树：`vocab`（ec:/fn: 词汇常量单源）+ `engine`（EventCalculus 结构与
//! 区间配对算法）。fuseki 装配（EcFnResolver + /ec/intervals 端点 + 缓存）在
//! rena-fuseki 侧（ADR-BS3：rena-sparql CustomFnResolver 注入零改核心）。

pub mod engine;
pub mod vocab;

pub use engine::{
    key_to_f64, parse_time_literal, time_lexical, EventCalculus, FluentKey, TimeKey, TimeKind,
    TIME_MIN,
};
