//! Rena unified API & Streamable-HTTP MCP gateway (`rena-apiserver`).
//!
//! Hosts SPI `Capability`, `Extension`, and `Compat` plugins under `/v1/plugins`, `/v1/api`,
//! `/v1/datasets`, `/v1/api/{group}/{version}[/datasets/{dataset}]/...`, and `/mcp` with fail-closed auth & ACL.

pub mod auth;
pub mod datasets_http;
pub mod datasets_mcp;
pub mod http;
pub mod mcp;
pub mod openapi;
pub mod state;

pub use auth::{
    resolve_effective_mcp_profile, resolve_verified_markings, resolve_verified_on_behalf_of,
    ApiAuthenticator, ApiAuthorizer, ApiCallerIdentity, CancelOnDrop, HEADER_MCP_PROFILE,
    HEADER_ON_BEHALF_OF, HEADER_PRINCIPAL_MARKINGS,
};
pub use datasets_mcp::WORLD_DATASET_TOOL;
pub use http::{plugin_error_response, router};
pub use mcp::{build_mcp_service, UnifiedMcpServer, UnifiedMcpService};
pub use openapi::build_openapi_document;
pub use state::{ApiServerState, GatewayConfig};
