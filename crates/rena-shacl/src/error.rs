//! ShaclError（详设 §3.3.8 错误契约）：
//! MalformedShape（解析期良构检查，HTTP 400）/ EvalError（求值期存储错误，HTTP 500）。
//! 未知约束组件不是错误（规范忽略 + WARN，走 ValidationReport.warnings，ADR-F4）；
//! 校验违例不是错误（走 ValidationReport，HTTP 422 映射属批 H 协议层）。

/// SHACL 校验错误（thiserror，详设 §3.3.8）
#[derive(Debug, thiserror::Error)]
pub enum ShaclError {
    /// shapes 图良构检查失败（path 非法/参数类型错误等，解析期）
    #[error("shapes 图良构检查失败（MalformedShape）: {0}")]
    MalformedShape(String),
    /// 求值期错误（存储错误上抛）
    #[error("校验求值期错误（EvalError）: {0}")]
    EvalError(String),
}
