//! rena-action — 行为层：Action/Function/Event（v2 骨架实化，批 AN，ADR-AN1~4）
//!
//! 设计圣经：`docs/research/深查/01-rena-行为层设计.md`（谓词表 §4.1 / 审计布局
//! §4.2 / 边界 case §6.1 / 失败模式 §6.2 / 事务边界论证 §7-2 / trait 签名 §10.2 /
//! v2-v3 分界 §10.4）。
//!
//! v2 骨架面（本批落地，严格按深查 §10.4 v2 列）：
//! - **ActionType RDF 定义 + 编译缓存**（`action_type`，ADR-AN2）——行为建模是
//!   数据不是代码（概念.md Action 条目）；
//! - **EditSet 统一 IR**（`edit`，ADR-AN1）——声明式（模板路径）与编程式（函数
//!   路径）合流于「先全量收集可检查的编辑集」（深查核心结论 3）；
//! - **单事务七阶段执行管线**（`executor`，ADR-AN3）——参数 SHACL 校验〔事务外〕
//!   → 开写事务 → 提交准则重估〔事务内，TOCTOU 口径深查 §5.4〕→ 编辑集生成 →
//!   校验 → 应用 → 审计〔同事务〕→ commit；
//! - **审计**（`audit`，ADR-AN4）——`urn:rena:sys:audit` 图，param 与 edit 的
//!   before/after 用 RDF 1.2 quoted triple（`Term::Triple`）；
//! - **Function**（`function`）——RDF4J 值语义 + TripleSource 式只读图访问，
//!   注册表同 IRI 后注册覆盖 + warn（对齐 Jena，深查 §2.1.1）。
//!
//! v3 项（深查 §10.4 v3 列）：WASM 函数后端、Event（ec:initiates/terminates
//! 事实产出）仍归后续；**批 CE（P3 #11 回拉）已落地**：
//! - 副作用（webhook）：`side_effect` SideEffectSink trait 注入面 + ActionType
//!   `rena:webhook` 声明编译 + commit 后逐声明投递（失败不回滚）+ 审计
//!   `rena:webhookStatus` 独立小事务回写（rena-action 零网络保持，ADR-CE2）；
//! - 撤销/revert：`revert`——审计自足逆编辑集 + 链一致性 409 + 版本验证
//!   持门管线（并发规范 §5 write_quads_validated 等价模式）+ 审计链
//!   `rena:reverts`；
//! - 批量 action：`ActionExecutor::submit_batch`（逐 action 独立单事务 +
//!   fail-fast 可配 + 等长同序回执）；
//! - Function 版本管理：注册表 (IRI, version) 双键并存 + `rena:functionVersion`
//!   定义钉版 + 提交 `?version=` 钉版（旧版 409 functionVersionConflict）+
//!   审计 `rena:functionVersion`；
//! - scenario CoW 库面：`scenario`（diff + 三方合并纯函数——HTTP 端点面归
//!   收口挂线）。
//!
//! Action 级权限模型归 rena-server acl.rs + rena-fuseki auth.rs（批 CE 同批）。

pub mod action_type;
pub mod audit;
pub mod chassis;
pub mod edit;
pub mod error;
pub mod executor;
pub mod function;
pub mod revert;
pub mod scenario;
pub mod side_effect;
pub mod simulation_facet;
pub mod vocab;

pub use action_type::{
    parse_action_type, ActionRegistry, ActionTypeKind, CompiledActionType, ModifyWhereSpec,
    SubmissionCriterion,
};
pub use audit::{audit_quads, audit_quads_at, fresh_exec_id, webhook_status_quads};
pub use chassis::CommitChassis;
pub use edit::{EditProvenance, EditSet, EditSource, QuadEdit, MAX_EDIT_SET};
pub use error::ActionError;
pub use executor::{ActionContext, ActionExecutor, ActionReceipt, ExecStatus, Submission};
pub use function::{ActionFunction, FunctionCx, Params};
pub use revert::{build_inverse_editset, check_chain_consistency, read_audit, AuditEntry};
pub use scenario::{scenario_diff, three_way_merge, MergeConflict, MergePlan, ScenarioDiff};
pub use side_effect::{SideEffectError, SideEffectSink};
pub use simulation_facet::{
    encode_action_type_with_simulation_facet, parse_simulation_facet, validate_simulation_facet,
    DualExecPath, SimEffect, SimNumericDomain, SimParamSpec, SimVisibility, SimulationFacet,
};
