//! oag: 词汇表单源（批 AP，ADR-AP2 定版）。
//!
//! 深查 03 §4.6（工具注册表 RDF 形态）+ §4.3（CoT 审计布局）的 oag: 谓词族
//! 常量——**单源放本 crate**（rena-action vocab.rs 同型先例：不改 rena-rdf
//! 不越界；深查 §11-7 的「词汇表公共常量归 rena-rdf 层」仍归后续批）。
//!
//! **命名空间定版（ADR-AP2）**：`oag: = <https://rena.dev/oag#>`——深查原文
//! 只用 `oag:` 前缀未给全 IRI；rena 既有先例 = rena: 行为层
//! `https://rena.dev/ns/`（rena-action vocab.rs），OAG 面独立子命名空间
//! `https://rena.dev/oag#` 与之平级、`#` 分隔与前缀形态一致。

use rena_rdf::term::NamedNode;

/// oag: 命名空间前缀（ADR-AP2 定版：`https://rena.dev/oag#`）
pub const OAG_NS: &str = "https://rena.dev/oag#";

/// OAG 审计命名图（批 AP ADR-AP3：深查 §4.3 `GRAPH <oag:audit>` 精神的 v2
/// 落地——平铺 quad + 独立命名图隔离业务查询面；深查原文示意名 `oag:audit`
/// 在 rena 落为 urn: 形态系统图名，与 rena-action `urn:rena:sys:audit` 同族）
pub const AUDIT_GRAPH: &str = "urn:rena:oag:audit";

// —— 工具定义面（深查 §4.6 谓词族）——

/// 类声明：`?t a oag:DataTool`（SPARQL 查询模板——论证 3 data 层）
pub const T_DATA_TOOL: &str = "DataTool";
/// 类声明：`?t a oag:LogicTool`（rena-action ActionFunction——论证 3 logic 层）
pub const T_LOGIC_TOOL: &str = "LogicTool";
/// 类声明：`?t a oag:ActionTool`（rena-action ActionType——论证 3 action 层）
pub const T_ACTION_TOOL: &str = "ActionTool";
/// 工具名（调用端点路径段；注册表主键）
pub const P_NAME: &str = "name";
/// 工具描述（发现端点呈现——LLM 工具选择依据）
pub const P_DESCRIPTION: &str = "description";
/// 审计档位（值 = oag:off/oag:calls/oag:full 三个体；缺省 = calls，论证 4）
pub const P_AUDIT_LEVEL: &str = "auditLevel";
/// DataTool：SPARQL SELECT 模板（`$paramName` 占位——§4.6）
pub const P_SPARQL: &str = "sparql";
/// DataTool：参数节点列表（每参数一节点，oag:pname/ptype/required/default）
pub const P_PARAM: &str = "param";
/// 参数名（占位符 `$pname` 对应名）
pub const P_PNAME: &str = "pname";
/// 参数类型（xsd datatype IRI——v2 元数据面，值校验不做，ADR-AP2）
pub const P_PTYPE: &str = "ptype";
/// 参数必填（xsd:boolean；缺省 false）
pub const P_REQUIRED: &str = "required";
/// 参数缺省值（字面量；调用方缺参时兜底）
pub const P_DEFAULT: &str = "default";
/// LogicTool：目标函数 IRI（rena-action ActionFunction 注册表主键）
pub const P_FUNCTION_IRI: &str = "functionIri";
/// ActionTool：目标 ActionType IRI（rena-action ActionRegistry 主键）
pub const P_ACTION_TYPE_IRI: &str = "actionTypeIri";
/// 是否显式声明视角安全（xsd:boolean；缺省 false —— Living Ontology 分支上 fail-closed 拦截 AutonomousAgent 旁路）
pub const P_PERSPECTIVE_SAFE: &str = "perspectiveSafe";

// —— 审计面谓词（深查 §4.3 精神的 v2 平铺布局，ADR-AP3）——

/// 类声明：`:call/{id} a oag:ToolCall`
pub const T_TOOL_CALL: &str = "ToolCall";
/// 工具名（oag:name 同值）
pub const P_TOOL: &str = "tool";
/// 工具层（data/logic/action——发现端点 "type" 同值）
pub const P_TOOL_TYPE: &str = "toolType";
/// 调用时刻（xsd:dateTime）
pub const P_AT: &str = "at";
/// 调用方（可选——auth 层身份 IRI 化，批 AO user_term 同口径）
pub const P_AGENT: &str = "agent";
/// 租户（xsd:integer——v1 存储 TenantId = u32）
pub const P_TENANT: &str = "tenant";
/// 调用状态（ok/Committed/NoOp/error）
pub const P_CALL_STATUS: &str = "callStatus";
/// 调用耗时（xsd:integer，毫秒）
pub const P_DURATION_MS: &str = "durationMs";
/// 回执摘要（ActionTool 委托的 exec_id；查询型 tool 缺省无）
pub const P_RECEIPT: &str = "receipt";
/// 参数摘要（每参数一条 quad：`"name=value"` 简单字面量——calls 档摘要级，
/// 保真参数/返回值 = full 档 v3，ADR-AP3）
pub const P_PARAM_SUMMARY: &str = "param";

// —— auditLevel 个体（论证 4：三档可配默认 calls）——

pub const AUDIT_OFF: &str = "off";
pub const AUDIT_CALLS: &str = "calls";
pub const AUDIT_FULL: &str = "full";

// —— 自演化 v1 谓词（批 BS ADR-BS9，深查 03 §6.3.4 / EvoKG 对标）——
// 挂 RDF 1.2 annotation 形态：`:s :p :o {| oag:confidence 0.9 ; oag:validFrom
// ... ; oag:validUntil ... |}` ——多候选值不覆盖（RDF 加性写入既有语义，
// 引擎不消解冲突），冲突检测走查询模板 + SHACL；查询面 =
// rena:bestCandidate 属性函数（rena-sparql 侧常量镜像见
// exec/physical.rs OAG_CONFIDENCE，两注释互指防漂移）

/// 候选值置信度（[0,1] 数值字面量，挂 reifier；bestCandidate 取最高分）
pub const P_CONFIDENCE: &str = "confidence";
/// 候选值生效起点（xsd:dateTime，闭区间含端）
pub const P_VALID_FROM: &str = "validFrom";
/// 候选值失效终点（xsd:dateTime，半开区间不含端）
pub const P_VALID_UNTIL: &str = "validUntil";

// —— Agent-KG 协同词汇（批 BW，ADR-BW1：agent: 命名空间定版）——
// `agent: = <https://rena.dev/agent#>`——与 oag: 平级的独立子命名空间
//（`#` 分隔与前缀形态一致）；承载 AgentMemory 八类命名图记忆布局的
// **机制**记录词汇（Session/Proposal/CommitRecord + 谓语族 + Proposal
// 状态个体）。批 BW2（ADR-BW2-2）：**语义** schema 词汇（AgentTurn/
// EpisodicEvent/inSession/turnIndex/observation/decision）迁往
// rena-agent-sdk vocab——命名空间仍由本模块 AGENT_NS + agent() 单源承载。

/// agent: 命名空间前缀（批 BW ADR-BW1 定版）
pub const AGENT_NS: &str = "https://rena.dev/agent#";

// —— 类声明（type 个体）——

/// session 图首条记录的类（subject = session 图 IRI 本身）
pub const T_SESSION: &str = "Session";
/// audit 图提案类（draft→promote 人在环状态机记录）
pub const T_PROPOSAL: &str = "Proposal";
/// audit 图提交回执类（approve 时落，IRI = `{proposal IRI}:commit`）
pub const T_COMMIT_RECORD: &str = "CommitRecord";

// —— 谓语族（local 名——经 agent() 组命名空间）——

/// 会话/轮次的 Agent 身份（简单字面量 agentId）
pub const P_AGENT_ID: &str = "agentId";
// 轮次时刻 `agent:at`（xsd:dateTime）**与 oag 审计面 P_AT 同 local 名共用**
//（上方既有 `pub const P_AT: &str = "at"`——`agent(vocab::P_AT)` 即 agent:at，
// 异命名空间零冲突，不重复定义）
/// 会话开启时刻（xsd:dateTime，session 图首条）
pub const P_OPENED_AT: &str = "openedAt";
/// 会话绑定的 MVCC 快照版本（xsd:integer）
pub const P_SNAPSHOT_VERSION: &str = "snapshotVersion";
/// 会话快照重绑时刻（xsd:dateTime，refresh 事务更新）
pub const P_REFRESHED_AT: &str = "refreshedAt";
/// Proposal 状态（值 = agent:Pending|Rejected|Executed 个体）
pub const P_STATE: &str = "state";
/// Proposal 指向的 draft 图（值 = draft 图 IRI）
pub const P_DRAFT_GRAPH: &str = "draftGraph";
/// 提交方（简单字面量 agentId）
pub const P_SUBMITTED_BY: &str = "submittedBy";
/// 提交时刻（xsd:dateTime）
pub const P_SUBMITTED_AT: &str = "submittedAt";
/// 提案摘要（string）
pub const P_SUMMARY: &str = "summary";
/// 决策方（简单字面量 reviewer 身份——HTTP 层透传）
pub const P_DECIDED_BY: &str = "decidedBy";
/// 决策时刻（xsd:dateTime）
pub const P_DECIDED_AT: &str = "decidedAt";
/// 驳回理由（string，Reject 时落）
pub const P_REJECT_REASON: &str = "rejectReason";
/// 三元组计数（xsd:integer——Proposal 提交时 = draft 条数；CommitRecord = promote 条数）
pub const P_TRIPLE_COUNT: &str = "tripleCount";
/// CommitRecord 指回 Proposal
pub const P_PROPOSAL: &str = "proposal";
/// promote 提交时刻（xsd:dateTime）
pub const P_COMMITTED_AT: &str = "committedAt";
/// promote 是否落 temporal 注解（xsd:boolean）
pub const P_ANNOTATED: &str = "annotated";
/// temporal 图双时态注解谓语（`<<s p o>> agent:recordedAt "T"^^xsd:dateTime`）
pub const P_RECORDED_AT: &str = "recordedAt";

// —— Proposal 状态个体（IRI = agent:Pending 等）——
//（批 BW2 ADR-BW2-4：终决型状态机——Modify 摘除后 Approved 词位从未使用，
// 一并摘除；Pending/Rejected/Executed 三态钉版）

pub const STATE_PENDING: &str = "Pending";
pub const STATE_REJECTED: &str = "Rejected";
pub const STATE_EXECUTED: &str = "Executed";

/// oag: 词汇构造（NamedNode）
pub fn oag(local: &str) -> NamedNode {
    NamedNode::new(format!("{OAG_NS}{local}"))
}

/// agent: 词汇构造（NamedNode，批 BW ADR-BW1）
pub fn agent(local: &str) -> NamedNode {
    NamedNode::new(format!("{AGENT_NS}{local}"))
}
