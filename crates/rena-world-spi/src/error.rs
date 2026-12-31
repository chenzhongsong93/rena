use thiserror::Error;

/// Unified error type returned across ON-HDS SPI boundaries.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum SpiError {
    #[error("invalid dimension specification: {0}")]
    InvalidDimension(String),
    #[error("unit mismatch in {context}: expected {expected}, got {actual}")]
    UnitMismatch {
        expected: String,
        actual: String,
        context: String,
    },
    #[error("unknown entity: {0}")]
    UnknownEntity(String),
    #[error("unknown property: {0}")]
    UnknownProperty(String),
    #[error("precondition failed: {0}")]
    PreconditionFailed(String),
    #[error("CAS conflict: expected head {expected}, actual {actual}")]
    CasConflict { expected: String, actual: String },
    #[error("admission denied: {0}")]
    AdmissionDenied(String),
    #[error("FOCUS_BUDGET_EXCEEDED: {0}")]
    FocusBudgetExceeded(String),
    #[error("non-finite numeric value: {0}")]
    NonFiniteNumber(String),
    #[error("execution budget exhausted: {0}")]
    BudgetExhausted(String),
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("policy error: {0}")]
    PolicyError(String),
    #[error("rebase precondition broken: {0}")]
    RebasePreconditionBroken(String),
    #[error("revert conflict: {0}")]
    RevertConflict(String),
    #[error("PROPOSAL_STALE: proposal '{proposal_id}' base head '{base_head}' differs from branch head '{current_head}'")]
    ProposalStale {
        proposal_id: String,
        base_head: String,
        current_head: String,
    },
    #[error("PROPOSAL_EXPIRED: proposal '{proposal_id}' expired at '{expires_at}' (anchored_at '{anchored_at}')")]
    ProposalExpired {
        proposal_id: String,
        expires_at: String,
        anchored_at: String,
    },
    #[error("PROPOSAL_IDEMPOTENCY_CONFLICT: {0}")]
    ProposalIdempotencyConflict(String),
    #[error("INVALID_PROPOSAL_TRANSITION: {0}")]
    InvalidProposalTransition(String),
    #[error("QUOTA_EXCEEDED: {0}")]
    QuotaExceeded(String),
    #[error("PAYLOAD_TOO_LARGE: {0}")]
    PayloadTooLarge(String),
    #[error("INVALID_SCHEMA: {0}")]
    InvalidSchema(String),
}

pub type SpiResult<T> = Result<T, SpiError>;

/// Formats a CAS conflict message and includes an explicit migration hint when a legacy `v1` head is submitted against a `v2:` branch.
pub fn format_cas_conflict(expected: &str, actual: &str) -> String {
    if crate::model::is_legacy_v1_head_digest(expected)
        && actual.starts_with(crate::model::HEAD_DIGEST_V2_PREFIX)
    {
        format!(
            "CAS conflict (Stale legacy v1 head_digest): expected '{expected}', actual '{actual}'; refresh the branch snapshot to migrate to v2: head_digest"
        )
    } else {
        format!("CAS conflict: expected head '{expected}', actual '{actual}'")
    }
}
