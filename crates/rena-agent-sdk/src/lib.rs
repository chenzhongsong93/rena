//! rena-agent-sdk — Agent 记忆**语义层参考实现**（批 BW2 新建，workspace
//! 第 13 成员；设计圣经 `specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md` §3）。
//!
//! **定位（ADR-POS1 边界公式）**：「Agent 友好 = 机制齐全 + 协议标准，
//! 不含语义」——数据库核心承诺 = rena-oag **机制层**（八类命名图布局
//! `urn:rena:agent:{ds}:{kind}` 单源 / 会话绑定 MVCC 快照 `AgentSessionTable`
//! / 图粒度权限 / draft→promote 两段写单事务 + 人在环终决）。本 crate =
//! 「什么是记忆 / 怎么检索」的**应用 schema 约定参考实现**：turn 对话模型
//! （`append_turn`：AgentTurn/turnIndex/observation/decision + episodic
//! 归档）与 recall 检索策略（窗口 + 关键词子串），批 BW2 从 rena-oag 迁出
//! （ADR-POS2 处置 = 独立薄 crate，测试资产随迁不废）。
//!
//! **非核心承诺**：应用可完全不用本 crate——用自己的 schema + SPARQL /
//! 命名图写读在机制层之上自建等价面（同样的图布局 + 自己的词汇）。本 crate
//! 语义可随时被应用自写替代；数据库二进制（rena-fuseki）不依赖本 crate。
//!
//! - **memory**：`TurnInput`/`append_turn`（session/episodic 写）+
//!   `RecallQuery`/`RecallKind`/`MemoryHit`/`recall`（v1 结构化检索——
//!   向量混合明确不做，spec 登记；应用可自行组合 rena:knn）；
//! - **vocab**：语义 schema 六常量（`AgentTurn`/`EpisodicEvent`/`inSession`/
//!   `turnIndex`/`observation`/`decision`）——命名空间复用
//!   `rena_oag::vocab::{AGENT_NS, agent}` 单源，不复制串值。

pub mod memory;
pub mod vocab;
