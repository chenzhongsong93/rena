//! agent: 语义 schema 词汇单源（批 BW2，ADR-BW2-2）。
//!
//! 本模块 = Agent 记忆**语义层**的应用 schema 约定（turn 对话模型 +
//! episodic 归档的记录词汇），批 BW2 从 rena-oag vocab.rs 迁出——
//! 机制词汇（`Session`/`Proposal`/`CommitRecord`/`state`/`draftGraph` 等
//! promote/会话面）**留 rena-oag** 不动。
//!
//! **命名空间单源**：常量仅 local 名，IRI 构造复用
//! `rena_oag::vocab::{AGENT_NS, agent}`——`agent: = <https://rena.dev/agent#>`
//! 串值不复制（ADR-BW1 定版，rena-oag vocab.rs 单源）。

// —— 类声明（type 个体）——

/// 会话轮次类（turn IRI = `{session 图 IRI}:turn-{n}`）
pub const T_AGENT_TURN: &str = "AgentTurn";
/// episodic 图归档事件类（IRI = `{turn IRI}:event`）
pub const T_EPISODIC_EVENT: &str = "EpisodicEvent";

// —— 谓语族（local 名——经 rena_oag::vocab::agent() 组命名空间）——

/// turn/event 归属会话（值 = session 图 IRI）
pub const P_IN_SESSION: &str = "inSession";
/// 会话内轮次序号（xsd:integer，1 起）
pub const P_TURN_INDEX: &str = "turnIndex";
/// 轮次观察（string）
pub const P_OBSERVATION: &str = "observation";
/// 轮次决策（string，可选）
pub const P_DECISION: &str = "decision";
// 轮次时刻 `agent:at`（xsd:dateTime）复用 rena-oag 审计面 P_AT 同 local 名
//（`agent(vocab::P_AT)` 即 agent:at——机制词汇留 oag，本 crate 不重复定义）
