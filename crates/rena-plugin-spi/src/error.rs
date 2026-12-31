use thiserror::Error;

/// Unified error type for `rena-plugin/1` registration, validation, and dynamic routing.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum PluginError {
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),
    #[error("duplicate plugin id '{0}'")]
    DuplicatePluginId(String),
    #[error("duplicate api group/version '{group}/{version}'")]
    DuplicateApiGroupVersion { group: String, version: String },
    #[error("duplicate http route registered: {0}")]
    DuplicateRoute(String),
    #[error("duplicate mcp tool registered: '{0}'")]
    DuplicateMcpTool(String),
    #[error("invalid plugin operation specification: {0}")]
    InvalidOperation(String),
    #[error("plugin '{plugin_id}' requires missing dependency '{dependency}'")]
    MissingDependency {
        plugin_id: String,
        dependency: String,
    },
    #[error("resource or endpoint not found: {0}")]
    NotFound(String),
    #[error("bad plugin request: {0}")]
    BadRequest(String),
    #[error("unprocessable entity: {0}")]
    UnprocessableEntity(String),
    #[error("conflict while handling plugin request: {0}")]
    Conflict(String),
    #[error("forbidden plugin operation: {0}")]
    Forbidden(String),
    #[error("rate or quota limit exceeded: {0}")]
    TooManyRequests(String),
    #[error("payload exceeds configured maximum limit: {0}")]
    PayloadTooLarge(String),
    #[error("not acceptable: {0}")]
    NotAcceptable(String),
    #[error("precondition required: {0}")]
    PreconditionRequired(String),
    #[error("{code} ({status}): {message}")]
    Structured {
        status: u16,
        code: String,
        message: String,
        details: serde_json::Value,
    },
    #[error("service or capability unavailable: {0}")]
    ServiceUnavailable(String),
    #[error("internal plugin error: {0}")]
    Internal(String),
}

/// Convenience result alias for plugin registration and dispatch operations.
pub type PluginResult<T> = Result<T, PluginError>;
