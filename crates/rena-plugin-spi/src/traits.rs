use crate::error::PluginResult;
use crate::extension::{PluginRequest, PluginResponse, ResourceSpec};
use crate::manifest::{PluginHealth, PluginManifest};
use crate::principal::McpToolBinding;
use std::sync::{atomic::AtomicBool, Arc};

/// Base contract implemented by every Rena plugin (capability, extension, or compat adapter).
pub trait RenaPlugin: Send + Sync {
    /// Returns the immutable self-describing manifest for this plugin.
    fn manifest(&self) -> PluginManifest;

    /// Reports current plugin readiness (`Ready` by default).
    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
    }
}

/// Extension plugin contract serving dynamic GVR HTTP resources and decoupled MCP tools.
pub trait ApiExtensionPlugin: RenaPlugin + Send + Sync {
    /// Declares all API resources and operations owned by this plugin's `(group, version)`.
    fn resources(&self) -> Vec<ResourceSpec>;

    /// Declares decoupled MCP golden primitive bindings; empty falls back to 1:1 `OperationSpec::mcp_tool`.
    fn mcp_tools(&self) -> Vec<McpToolBinding> {
        Vec::new()
    }

    /// Executes an authorized HTTP or MCP request routed by the unified API gateway.
    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse>;

    /// Cancellation-aware execution entry called by gateways supporting `CancelOnDrop`.
    fn handle_with_cancel(
        &self,
        req: PluginRequest,
        _cancel: Arc<AtomicBool>,
    ) -> PluginResult<PluginResponse> {
        self.handle(req)
    }
}
