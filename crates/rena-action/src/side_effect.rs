//! SideEffectSink —— Action 副作用（webhook/通知）投递 trait（批 CE，P3 #11
//! 回拉①；批 AN lib.rs v3 项「副作用（webhook/通知）」回拉落地）。
//!
//! ## 架构约束（ADR-CE2 零网络红线保持）
//!
//! rena-action **零网络**——本 trait 是纯注入面：投递实现（HTTP webhook）落
//! rena-fuseki（`HttpSideEffectSink`，reqwest blocking + std 线程垫片，批 AR
//! provider_http 先例）。executor 在 **commit 成功后**逐声明调用
//! `deliver`——投递失败**绝不回滚已提交事务**（任务书铁律；结果回写审计图，
//! 独立小事务，audit.rs `webhook_status_quads`）。
//!
//! ## 失败语义
//!
//! `deliver` 返回 Err 只意味着「本次投递未确认成功」——调用方（executor）
//! 不区分网络错/对端 4xx/5xx/白名单拒绝，统一记审计 `rena:webhookStatus`
//! 并 WARN 日志；重试策略（若有）属实现内部事务（fuseki 侧 5s 超时 + 1 次
//! 重试，任务书钉版）。

use crate::executor::ActionReceipt;
use std::fmt;

/// 副作用投递错误（原因串入审计 webhookStatus 字面量——不泄漏 secret/内部
/// 结构，实现侧负责净化）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideEffectError(pub String);

impl fmt::Display for SideEffectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "副作用投递失败: {}", self.0)
    }
}

impl std::error::Error for SideEffectError {}

/// 副作用投递汇（commit 后逐声明投递；注入面——rena-action 零网络，
/// ADR-CE2）
pub trait SideEffectSink: Send + Sync {
    /// 投递一次 webhook：`url` = ActionType 声明的 `rena:webhook` 目标
    ///（编译期已归一为 IRI 串），`payload` = 本次执行回执。
    /// Ok = 对端确认接收；Err = 未确认（调用方记审计，不回滚事务）。
    fn deliver(&self, url: &str, payload: &ActionReceipt) -> Result<(), SideEffectError>;
}
