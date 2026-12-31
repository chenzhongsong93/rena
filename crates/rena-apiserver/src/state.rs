use crate::auth::{ApiAuthenticator, ApiAuthorizer};
use rena_plugin_spi::{
    ApiGroupSummary, ApiOp, ApiVersionDiscovery, DatasetAdminPort, HttpVerb, PluginInventoryEntry,
    PluginRegistry, PluginResult, RegisteredMcpTool, ResolvedHttpRoute, ResolvedMcpRoute,
};
use std::sync::{Arc, RwLock};

/// Gateway configuration controlling MCP host checks and HTTP CORS behavior.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub mcp_allowed_hosts: Vec<String>,
    pub allow_cors: bool,
    pub max_body_bytes: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            mcp_allowed_hosts: Vec::new(),
            allow_cors: true,
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Shared state owned by `rena-apiserver` routers and MCP handlers.
#[derive(Clone)]
pub struct ApiServerState {
    registry: Arc<RwLock<PluginRegistry>>,
    dataset_admin: Option<Arc<dyn DatasetAdminPort>>,
    authenticator: Option<Arc<dyn ApiAuthenticator>>,
    authorizer: Option<Arc<dyn ApiAuthorizer>>,
    config: GatewayConfig,
}

impl ApiServerState {
    /// Creates gateway state wrapping a `PluginRegistry` after verifying dependency integrity.
    pub fn try_new(registry: PluginRegistry) -> PluginResult<Self> {
        registry.validate_dependencies()?;
        Ok(Self {
            registry: Arc::new(RwLock::new(registry)),
            dataset_admin: None,
            authenticator: None,
            authorizer: None,
            config: GatewayConfig::default(),
        })
    }

    /// Creates gateway state wrapping an already shared `PluginRegistry`.
    pub fn from_shared_registry(registry: Arc<RwLock<PluginRegistry>>) -> PluginResult<Self> {
        {
            let guard = registry.read().map_err(|_| {
                rena_plugin_spi::PluginError::Internal("registry lock poisoned".into())
            })?;
            guard.validate_dependencies()?;
        }
        Ok(Self {
            registry,
            dataset_admin: None,
            authenticator: None,
            authorizer: None,
            config: GatewayConfig::default(),
        })
    }

    /// Attaches the shared native dataset control port serving `/v1/datasets` & `world_dataset`.
    pub fn with_dataset_admin(mut self, dataset_admin: Option<Arc<dyn DatasetAdminPort>>) -> Self {
        self.dataset_admin = dataset_admin;
        self
    }

    /// Attaches an HTTP/MCP authenticator (`None` leaves gateway open for local dev mode).
    pub fn with_authenticator(mut self, authenticator: Option<Arc<dyn ApiAuthenticator>>) -> Self {
        self.authenticator = authenticator;
        self
    }

    /// Attaches a scope-aware ACL authorizer (`None` skips fine-grained ACL checks).
    pub fn with_authorizer(mut self, authorizer: Option<Arc<dyn ApiAuthorizer>>) -> Self {
        self.authorizer = authorizer;
        self
    }

    /// Overrides the gateway runtime configuration.
    pub fn with_config(mut self, config: GatewayConfig) -> Self {
        self.config = config;
        self
    }

    /// Appends allowed Host headers passed to `rmcp::StreamableHttpServerConfig`.
    pub fn with_mcp_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.config.mcp_allowed_hosts = hosts;
        self
    }

    pub fn dataset_admin(&self) -> Option<&Arc<dyn DatasetAdminPort>> {
        self.dataset_admin.as_ref()
    }

    pub fn default_dataset_name(&self) -> &str {
        self.dataset_admin
            .as_deref()
            .map(DatasetAdminPort::default_dataset)
            .unwrap_or("default")
    }

    pub fn authenticator(&self) -> Option<&Arc<dyn ApiAuthenticator>> {
        self.authenticator.as_ref()
    }

    pub fn authorizer(&self) -> Option<&Arc<dyn ApiAuthorizer>> {
        self.authorizer.as_ref()
    }

    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    pub(crate) fn list_plugins(&self) -> Vec<PluginInventoryEntry> {
        self.registry
            .read()
            .map(|guard| guard.list_plugins())
            .unwrap_or_default()
    }

    pub(crate) fn list_api_groups(&self) -> Vec<ApiGroupSummary> {
        self.registry
            .read()
            .map(|guard| guard.list_api_groups())
            .unwrap_or_default()
    }

    pub(crate) fn discover_api_version(
        &self,
        group: &str,
        version: &str,
    ) -> Option<ApiVersionDiscovery> {
        self.registry
            .read()
            .ok()
            .and_then(|guard| guard.discover_api_version(group, version))
    }

    pub(crate) fn preferred_version(&self, group: &str) -> Option<String> {
        self.registry
            .read()
            .ok()
            .and_then(|guard| guard.preferred_version(group))
    }

    pub(crate) fn list_api_discoveries(&self) -> Vec<ApiVersionDiscovery> {
        let Ok(guard) = self.registry.read() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for summary in guard.list_api_groups() {
            for version in &summary.versions {
                if let Some(disc) = guard.discover_api_version(&summary.group, version) {
                    out.push(disc);
                }
            }
        }
        out
    }

    pub(crate) fn classify_http_op(
        &self,
        group: &str,
        version: &str,
        method: HttpVerb,
        relative_path: &str,
        scoped: bool,
    ) -> Option<ApiOp> {
        self.registry
            .read()
            .ok()
            .and_then(|guard| guard.classify_http_op(group, version, method, relative_path, scoped))
    }

    pub(crate) fn resolve_http(
        &self,
        group: &str,
        version: &str,
        method: HttpVerb,
        relative_path: &str,
        scoped: bool,
    ) -> Option<ResolvedHttpRoute> {
        self.registry
            .read()
            .ok()
            .and_then(|guard| guard.resolve_http(group, version, method, relative_path, scoped))
    }

    pub(crate) fn list_mcp_tools(&self) -> Vec<RegisteredMcpTool> {
        self.registry
            .read()
            .map(|guard| guard.list_mcp_tools())
            .unwrap_or_default()
    }

    pub(crate) fn resolve_mcp_tool(&self, tool_name: &str) -> Option<ResolvedMcpRoute> {
        self.registry
            .read()
            .ok()
            .and_then(|guard| guard.resolve_mcp_tool(tool_name))
    }
}
