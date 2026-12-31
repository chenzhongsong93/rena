//! Pure lightweight SPI crate for Rena plugin manifests, GVR discovery, and unified HTTP/MCP routing.

pub mod dataset_admin;
pub mod error;
pub mod extension;
pub mod manifest;
pub mod principal;
pub mod registry;
pub mod traits;

pub use dataset_admin::{
    BackupDatasetRequest, BranchGcEntry, CreateDatasetRequest, DatasetAdminPort, DatasetGcReport,
    DatasetGcRequest, DatasetOpReceipt, DatasetQuotaPatch, DatasetQuotaView, DatasetRecord,
};
pub use error::{PluginError, PluginResult};
pub use extension::{
    is_valid_mcp_tool_name, match_path_template, parse_path_template, ApiGroupSummary, ApiOp,
    ApiVersionDiscovery, HttpVerb, McpToolSpec, OperationSpec, PathSegment, PluginInventoryEntry,
    PluginRequest, PluginResponse, RegisteredMcpTool, RequestTransport, ResourceScope,
    ResourceSpec, API_PROTOCOL_V1,
};
pub use manifest::{
    is_valid_plugin_id, is_valid_segment, is_valid_version, PluginHealth, PluginHealthStatus,
    PluginKind, PluginManifest, PLUGIN_CONTRACT_V1,
};
pub use principal::{
    parse_marking_header, CallerPrincipalKind, McpProfile, McpToolBinding, PluginCaller,
};
pub use registry::{PluginRegistry, ResolvedHttpRoute, ResolvedMcpRoute};
pub use traits::{ApiExtensionPlugin, RenaPlugin};
