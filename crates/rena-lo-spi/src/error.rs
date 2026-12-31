use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Living Ontology v2 统一错误类型（L5a 纯契约层，领域中立）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Error)]
pub enum LoError {
    #[error("boot self-check failed: {0}")]
    BootSelfCheckFailed(String),
    #[error("rmeta meta-vocabulary is read-only: {0}")]
    RmetaVocabReadOnly(String),
    #[error("schema parse error: {0}")]
    SchemaParse(String),
    #[error("schema meta-SHACL violation: {message}")]
    SchemaShaclViolation {
        message: String,
        violations: Vec<String>,
    },
    #[error("SRL ruleset unstratifiable or syntax error: {0}")]
    SrlRulesetError(String),
    #[error("epoch conflict: expected={expected}, actual={actual}")]
    EpochConflict { expected: u64, actual: u64 },
    #[error("write conflict: {0}")]
    WriteConflict(String),
    #[error("authority conflict: {0}")]
    AuthorityConflict(String),
    #[error("precondition required: {0}")]
    PreconditionRequired(String),
    #[error("format not acceptable: {0}")]
    NotAcceptable(String),
    #[error("bad request ({pointer}): {message}")]
    BadRequest {
        pointer: String,
        code: String,
        message: String,
        expected: String,
    },
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    #[error("{code} ({status}): {message}")]
    Structured {
        status: u16,
        code: String,
        message: String,
        details: serde_json::Value,
    },
    #[error("forbidden operation: {0}")]
    Forbidden(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("storage error: {0}")]
    Storage(String),
    #[error("internal error: {0}")]
    Internal(String),
}

pub type LoResult<T> = Result<T, LoError>;
