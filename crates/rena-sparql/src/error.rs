//! rena-sparql 错误类型（thiserror，不变量 8：错误返回不 panic）

use thiserror::Error;

#[derive(Debug, Error)]
pub enum QueryError {
    #[error("parse error: {0}")]
    Parse(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("eval error: {0}")]
    Eval(String),
    /// 未知函数（批 J T1 评审修复 B-M-2）：查询级**静态性**错误——SPARQL
    /// 协议口径下应 400（对齐 Jena/ARQ 编译期报错），与运行时求值错误
    /// （Eval → 500）区分；HTTP 映射见 rena-fuseki routes.rs query_error_response
    #[error("unknown function: {0}")]
    UnknownFunction(String),
    /// 资源超限（批 K T2，Debt #57 护栏路线，ADR-K3）：查询级**静态性**错误——
    /// EXISTS 求值次数超 MAX_EXISTS_EVALS 预算 → 拒查（HTTP 400 语义，
    /// 与链护栏/深度预算同族：病态查询放大面收口，合法查询零压迫）；
    /// HTTP 映射见 rena-fuseki routes.rs query_error_response
    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),
    /// `#148`（H8/H10）：进程级全局查询内存池耗尽——查询级静态错误，
    /// HTTP 层映射 `503 Service Unavailable` + `Retry-After: 1`（绝不与单查询 `400` 混用）
    #[error("global query memory pool exhausted: {0}")]
    GlobalMemoryExhausted(String),
    /// `#148`（H5）：底层存储冷读介质损坏/IO 错误——查询级静态错误，
    /// HTTP 层发头前映射 `500 Internal Server Error`（绝不静默丢行返 `200`）
    #[error("storage error: {0}")]
    Storage(String),
    /// `#151`（`V6-B06`）：集群写提交状态不确定（超时/失联/降级），闭锁后续写直至新任期追平
    #[error("write outcome uncertain: {0}")]
    WriteOutcomeUncertain(String),
}

/// 表达式求值错误（批 J T1，ADR-J1 两分层）
///
/// - **静态性错误（查询级）**：`UnknownFunction`、`ResourceLimit`、`GlobalMemoryExhausted`、
///   `Storage`——eval_filter/Extend/COALESCE/聚合均不回落，向上传播终止整查；
/// - **值类型错误（运行时，保持现状）**：FILTER → false、BIND → 不绑定、
///   聚合 → 该行跳过、COALESCE → 回落下一候选。
#[derive(Debug, Error)]
pub enum ExprError {
    #[error("unknown function: {0}")]
    UnknownFunction(String),
    #[error("expression error: {0}")]
    Value(String),
    /// 资源超限（批 K T2，Debt #57 护栏路线）：单查询超预算 → HTTP 400
    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),
    /// `#148`（H8）：进程级全局查询内存池耗尽 → 查询级静态错误，FILTER/OPTIONAL 绝不吞错
    #[error("global query memory pool exhausted: {0}")]
    GlobalMemoryExhausted(String),
    /// `#148`（H5）：存储冷读介质损坏 → 查询级静态错误，FILTER/OPTIONAL 绝不吞错
    #[error("storage error: {0}")]
    Storage(String),
}

impl ExprError {
    /// 是否为查询级静态性错误（超预算/全局池耗尽/存储损坏均不逐行回落，整查拒绝）
    pub fn is_static(&self) -> bool {
        matches!(
            self,
            ExprError::UnknownFunction(_)
                | ExprError::ResourceLimit(_)
                | ExprError::GlobalMemoryExhausted(_)
                | ExprError::Storage(_)
        )
    }

    pub fn from_storage(err: rena_storage::StorageError) -> Self {
        Self::Storage(err.to_string())
    }
}

impl QueryError {
    pub fn from_storage(err: rena_storage::StorageError) -> Self {
        match err {
            rena_storage::StorageError::WriteOutcomeUncertain(msg) => {
                Self::WriteOutcomeUncertain(msg)
            }
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<ExprError> for QueryError {
    fn from(e: ExprError) -> Self {
        match e {
            ExprError::UnknownFunction(f) => QueryError::UnknownFunction(f),
            ExprError::Value(msg) => QueryError::Eval(msg),
            ExprError::ResourceLimit(msg) => QueryError::ResourceLimit(msg),
            ExprError::GlobalMemoryExhausted(msg) => QueryError::GlobalMemoryExhausted(msg),
            ExprError::Storage(msg) => QueryError::Storage(msg),
        }
    }
}
