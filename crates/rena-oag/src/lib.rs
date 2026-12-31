//! rena-oag — AI Native 接口：GraphRAG 原语与 OAG tools。
//!
//! **批 AO（ADR-AO1~AO3）首次实化**（从 1 行骨架）：设计圣经
//! `docs/research/深查/03-rena-GraphRAG后端设计.md` §10.2 v2 骨架的最小
//! 子集（ppr + bulk_insert）。
//!
//! **批 AP（ADR-AP1~AP3）tools 注册表 + 审计 calls 档**（§10.2 件 5 + 件 7
//! + 批 AO 降级裁决 #1 归口）：
//! - **tools**（ADR-AP2）：三层工具注册表（data = SPARQL SELECT 模板 /
//!   logic = rena-action ActionFunction / action = rena-action ActionType）
//!   ——RDF quads 装载即注册（编译期校验 fail-closed）+ to_quads 序列化 +
//!   DataTool 参数安全词法化/占位替换（深查 §4.6 + 论证 3）；
//! - **audit**（ADR-AP3）：三档 AuditLevel（off/calls/full——full 注册期
//!   拒绝防静默错档）+ ToolCall 审计（平铺 quad 布局 + 独立小事务写入，
//!   `urn:rena:oag:audit` 图——深查 §4.3 精神 + 论证 4）；
//! - **vocab**：oag: 词汇表单源（命名空间定版 `https://rena.dev/oag#`）。
//!
//! 深查 §10.1 的其余模块（propfn.rs 胶水/confidence.rs/streaming.rs）=
//! v3（深查 §10.2「v2 明确不做」+ §10.3）。
//!
//! **批 BW（ADR-BW1~BW5）Agent-KG 协同 v2 骨架**（P3 验收 12 前半，spec
//! `specs/2026-09-03-batchbw-agentkg-design/spec.md`）——
//! **批 BW2 定位处置后（ADR-POS1/BW2-2/BW2-4，spec
//! `specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md`）
//! 本 crate = 纯机制层**：
//! - **memory**：八类命名图记忆布局 IRI 单源（`urn:rena:agent:{ds}:{kind}`）、
//!   会话绑定 MVCC 快照（AgentSessionTable 持 D::G 钉扎——disk 原生冻结/
//!   memory 降级诚实）、context 邻域 BFS 原语、draft→promote 两段写
//!   （submit + 人在环**终决** review——ReviewDecision::Modify 已摘除，
//!   应用侧等价 = reject + 改 draft + 重提）；
//! - **permission**：Agent 权限 v1（AgentScope 五域 + 基线集——Agent 默认
//!   只写 draft/session，DirectWriteSemantic 恒拒且 v1 无授予通道）；
//! - **vocab**：agent: 词汇表机制面（`https://rena.dev/agent#`——Session/
//!   Proposal/CommitRecord 记录词汇 + 状态个体 Pending/Rejected/Executed）。
//!
//! **语义层不在本 crate**：turn 对话模型（append_turn/TurnInput）+ recall
//! 检索策略 + AgentTurn/EpisodicEvent 等应用 schema 词汇已迁
//! `rena-agent-sdk`（批 BW2 新建，应用侧可选参考实现，非数据库核心承诺）。

pub mod audit;
pub mod bulk_insert;
pub mod memory;
pub mod permission;
pub mod ppr;
pub mod tools;
pub mod vocab;
