//! rena: 行为层词汇表单源（批 AN，ADR-AN2）。
//!
//! 深查 01 §4.1 谓词表的 rena: 命名空间常量——**单源放本 crate**（不改 rena-rdf，
//! 避免越界改核心；深查 §11-7 建议的「词汇表公共常量归 rena-rdf 层」属后续批）。
//! 其余词汇（sh:/rdf:/xsd:）复用 rena-shacl `shape::{sh, rdf_nn, xsd_nn}` 单源，
//! 不在本 crate 重复定义。

use rena_rdf::term::NamedNode;

/// rena: 命名空间前缀（深查 01 §4.1：`rena: <https://rena.dev/ns/>`）
pub const RENA_NS: &str = "https://rena.dev/ns/";

/// 审计系统命名图（深查 01 §4.2：`urn:rena:sys:audit`，审计与数据同事务写入）
pub const AUDIT_GRAPH: &str = "urn:rena:sys:audit";

/// 参数焦点节点 IRI（执行期临时构造的参数装配节点——事务外 SHACL 校验的
/// focus node，永不落库；准则查询 `$this` 预绑目标）
pub const ACTION_FOCUS: &str = "urn:rena:action:focus";

// —— ActionType 定义面谓词（深查 §4.1 表 Action type 组成列）——

/// 类声明：`?at a rena:ActionType`
pub const T_ACTION_TYPE: &str = "ActionType";
/// 版本：`?at rena:version "N"^^xsd:integer`（必须正整数，对应 Palantir type version 自增）
pub const P_VERSION: &str = "version";
/// 目标类：`?at rena:targetClass ex:SomeClass`
pub const P_TARGET_CLASS: &str = "targetClass";
/// 参数契约：`?at rena:parameterShape ?shape`（SHACL NodeShape 直接引用，不内嵌解析）
pub const P_PARAMETER_SHAPE: &str = "parameterShape";
/// 提交准则：`?at rena:submissionCriteria ?c . ?c a sh:SPARQLConstraint; sh:select "..."; sh:message "..."`
pub const P_SUBMISSION_CRITERIA: &str = "submissionCriteria";
/// 写模板：`?at rena:updateTemplate "SPARQL Update 文本"`（与 functionRule 互斥）
pub const P_UPDATE_TEMPLATE: &str = "updateTemplate";
/// 编程式规则：`?at rena:functionRule <fn-iri>`（独占——存在时无 updateTemplate/sh:rule）
pub const P_FUNCTION_RULE: &str = "functionRule";
/// 批 CE（P3 #11 回拉①）：webhook 声明——`?at rena:webhook <url>`（IRI 或字符串
/// 字面量；0..n 条，commit 成功后逐声明投递，失败不回滚已提交事务）
pub const P_WEBHOOK: &str = "webhook";
/// 批 CE（P3 #11 回拉④）：函数版本钉版声明——`?at rena:functionVersion "N"^^xsd:integer`
/// （仅与 functionRule 同现合法；缺省 = 提交时解析最新版）
pub const P_FUNCTION_VERSION: &str = "functionVersion";

// —— WP-P3-2（#135）：ActionType 仿真切面词汇（单源双路，L0-L4 零 rena-world-* 依赖）——

pub const P_SIMULATION_FACET: &str = "simulationFacet";
pub const T_SIMULATION_FACET: &str = "SimulationFacet";
pub const P_SIM_ACTION_ID: &str = "simActionId";
pub const P_SIM_PARAM: &str = "simParam";
pub const T_SIM_PARAM: &str = "SimParam";
pub const P_PARAM_NAME: &str = "paramName";
pub const P_PARAM_TYPE: &str = "paramType";
pub const P_PARAM_UNIT: &str = "paramUnit";
pub const P_PARAM_IS_ACTOR: &str = "paramIsActor";
pub const P_DOMAIN_VALUES: &str = "domainValues";
pub const P_DOMAIN_MIN: &str = "domainMin";
pub const P_DOMAIN_MAX: &str = "domainMax";
pub const P_DOMAIN_STEP: &str = "domainStep";
pub const P_PRECONDITION: &str = "precondition";
pub const P_SIM_EFFECT: &str = "simEffect";
pub const T_SIM_EFFECT: &str = "SimEffect";
pub const P_EFFECT_OP: &str = "effectOp";
pub const P_EFFECT_TARGET: &str = "effectTarget";
pub const P_EFFECT_PREDICATE: &str = "effectPredicate";
pub const P_EFFECT_VALUE: &str = "effectValue";
pub const P_EFFECT_STOCK: &str = "effectStock";
pub const P_EFFECT_SCALAR: &str = "effectScalar";
pub const P_EFFECT_FROM: &str = "effectFrom";
pub const P_EFFECT_DELTA: &str = "effectDelta";
pub const P_EFFECT_DELTA_PARAM: &str = "effectDeltaParam";
pub const P_EFFECT_DELTA_FACTOR: &str = "effectDeltaFactor";
pub const P_EFFECT_HOLDER: &str = "effectHolder";
pub const P_EFFECT_CLAIM: &str = "effectClaim";
pub const P_EFFECT_TRUTH: &str = "effectTruth";
pub const P_EFFECT_SOURCE: &str = "effectSource";
pub const P_ORDER: &str = "order";
pub const P_VISIBILITY: &str = "visibility";
pub const P_WITNESS: &str = "witness";

// —— 审计面谓词（深查 §4.2 审计条目布局）——

/// 类声明：`:exec/{id} a rena:ActionExecution`
pub const T_ACTION_EXECUTION: &str = "ActionExecution";
pub const P_ACTION_TYPE: &str = "actionType";
pub const P_ACTION_TYPE_VERSION: &str = "actionTypeVersion";
pub const P_TENANT: &str = "tenant";
pub const P_SUBMITTED_BY: &str = "submittedBy";
pub const P_SUBMITTED_AT: &str = "submittedAt";
pub const P_STATUS: &str = "status";
/// 参数（quoted triple 承载：`rena:param << :exec rena:paramX value >>`）
pub const P_PARAM: &str = "param";
/// 编辑 after（quoted triple 承载：`rena:edit << s p o >>`）
pub const P_EDIT: &str = "edit";
/// 编辑 before（quoted triple 承载：`rena:before << s p o >>`——Delete 捕获的旧值）
pub const P_BEFORE: &str = "before";
/// WP-P2-1（DEC-014）：命名图编辑 after（嵌套 quoted triple：`rena:quadEdit << <g> rena:asserts << s p o >> >>`）
pub const P_QUAD_EDIT: &str = "quadEdit";
/// WP-P2-1（DEC-014）：命名图编辑 before（嵌套 quoted triple：`rena:quadBefore << <g> rena:asserts << s p o >> >>`）
pub const P_QUAD_BEFORE: &str = "quadBefore";
/// WP-P2-1（DEC-014）：命名图断言谓词（外层 quoted triple 主语 = `<g>`、宾语 = `<< s p o >>`）
pub const P_ASSERTS: &str = "asserts";
/// WP-P2-1（DEC-014）：`CommitChassis` 受控分支/多图原子提交的合成 ActionType 个体
pub const T_WORLD_COMMIT: &str = "WorldCommit";
/// 批 CE（P3 #11 回拉①）：webhook 投递结果——`<<exec rena:webhook <url>>>
/// rena:webhookStatus "ok"|"error: …"`（quoted triple 主语定位投递目标；
/// 投递在 commit 后异步层，独立小事务写入，失败不回滚已提交事务）
pub const P_WEBHOOK_STATUS: &str = "webhookStatus";
/// 批 CE（P3 #11 回拉③）：revert 审计链——`newExec rena:reverts <原 exec_id>`
pub const P_REVERTS: &str = "reverts";
/// 批 CE（P3 #11 回拉③）：revert 执行的合成 ActionType 个体
///（`newExec rena:actionType rena:RevertAction`）
pub const T_REVERT_ACTION: &str = "RevertAction";

/// 执行状态个体：成功提交（含非空编辑集）
pub const STATUS_COMMITTED: &str = "Committed";
/// 执行状态个体：空编辑集合法提交（深查 §6.1：no-op 合法，审计记 NoOp）
pub const STATUS_NO_OP: &str = "NoOp";
/// 批 CE（P3 #11 回拉③批量面）：失败执行状态个体——**结构性不进审计图**
///（失败不 commit 即零残留，批 AN 铁律）；仅 audit_quads 穷尽匹配防御臂使用
pub const STATUS_FAILED: &str = "Failed";

/// rena: 词汇构造（NamedNode）
pub fn rena(local: &str) -> NamedNode {
    NamedNode::new(format!("{RENA_NS}{local}"))
}
