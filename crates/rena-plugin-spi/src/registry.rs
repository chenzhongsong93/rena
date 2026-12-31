use crate::error::{PluginError, PluginResult};
use crate::extension::{
    match_parsed_segments, split_actual_path, ApiGroupSummary, ApiOp, ApiVersionDiscovery,
    HttpVerb, McpToolSpec, OperationSpec, PathSegment, PluginInventoryEntry, RegisteredMcpTool,
    ResourceScope, ResourceSpec, API_PROTOCOL_V1,
};
use crate::manifest::{PluginKind, PluginManifest};
use crate::principal::McpToolBinding;
use crate::traits::{ApiExtensionPlugin, RenaPlugin};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

#[derive(Clone)]
struct RouteEntry {
    group: String,
    version: String,
    scope: ResourceScope,
    operation: OperationSpec,
    segments: Vec<PathSegment>,
    segment_weights: Vec<u8>,
    total_weight: usize,
}

/// Resolved HTTP extension target returned by [`PluginRegistry::resolve_http`].
#[derive(Clone)]
pub struct ResolvedHttpRoute {
    pub plugin: Arc<dyn ApiExtensionPlugin>,
    pub group: String,
    pub version: String,
    pub scope: ResourceScope,
    pub operation: OperationSpec,
    pub path_params: BTreeMap<String, String>,
}

impl fmt::Debug for ResolvedHttpRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedHttpRoute")
            .field("group", &self.group)
            .field("version", &self.version)
            .field("scope", &self.scope)
            .field("operation", &self.operation)
            .field("path_params", &self.path_params)
            .finish()
    }
}

/// Resolved MCP tool target returned by [`PluginRegistry::resolve_mcp_tool`].
#[derive(Clone)]
pub struct ResolvedMcpRoute {
    pub plugin: Arc<dyn ApiExtensionPlugin>,
    pub group: String,
    pub version: String,
    pub scope: ResourceScope,
    pub operation: OperationSpec,
    pub tool: McpToolSpec,
    pub binding: McpToolBinding,
    pub decoupled: bool,
}

impl fmt::Debug for ResolvedMcpRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedMcpRoute")
            .field("group", &self.group)
            .field("version", &self.version)
            .field("scope", &self.scope)
            .field("operation", &self.operation)
            .field("tool", &self.tool)
            .finish()
    }
}

/// Central plugin and GVR API/MCP route registry shared by `rena-apiserver` and `rena`.
type McpRegistryEntry = (
    RegisteredMcpTool,
    Arc<dyn ApiExtensionPlugin>,
    OperationSpec,
    ResourceScope,
    bool,
);

#[derive(Default)]
pub struct PluginRegistry {
    plugins: BTreeMap<String, Arc<dyn RenaPlugin>>,
    extensions: BTreeMap<(String, String), Arc<dyn ApiExtensionPlugin>>,
    resources_by_gv: BTreeMap<(String, String), Vec<ResourceSpec>>,
    routes: Vec<RouteEntry>,
    route_keys: BTreeSet<(String, String, HttpVerb, String)>,
    operation_ids: BTreeSet<String>,
    mcp_tools: BTreeMap<String, McpRegistryEntry>,
}

impl fmt::Debug for PluginRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginRegistry")
            .field("plugin_ids", &self.plugins.keys().collect::<Vec<_>>())
            .field(
                "api_group_versions",
                &self.extensions.keys().collect::<Vec<_>>(),
            )
            .field("route_count", &self.routes.len())
            .field("mcp_tool_count", &self.mcp_tools.len())
            .finish()
    }
}

impl PluginRegistry {
    /// Creates an empty plugin registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a `Capability` or `Compat` plugin after validating its manifest and ID uniqueness.
    pub fn register_plugin(&mut self, plugin: Arc<dyn RenaPlugin>) -> PluginResult<()> {
        let manifest = plugin.manifest();
        manifest.validate()?;
        if manifest.kind == PluginKind::Extension {
            return Err(PluginError::InvalidManifest(format!(
                "extension plugin '{}' must be registered via register_extension",
                manifest.id
            )));
        }
        if self.plugins.contains_key(&manifest.id) {
            return Err(PluginError::DuplicatePluginId(manifest.id));
        }
        self.plugins.insert(manifest.id, plugin);
        Ok(())
    }

    /// Registers an `Extension` plugin with full GVR, HTTP path, and MCP tool conflict checks.
    pub fn register_extension(&mut self, plugin: Arc<dyn ApiExtensionPlugin>) -> PluginResult<()> {
        let manifest = plugin.manifest();
        manifest.validate()?;
        if manifest.kind != PluginKind::Extension {
            return Err(PluginError::InvalidManifest(format!(
                "plugin '{}' has kind {:?}, expected Extension for register_extension",
                manifest.id, manifest.kind
            )));
        }
        if self.plugins.contains_key(&manifest.id) {
            return Err(PluginError::DuplicatePluginId(manifest.id));
        }
        let gv = (manifest.group.clone(), manifest.version.clone());
        if self.extensions.contains_key(&gv) {
            return Err(PluginError::DuplicateApiGroupVersion {
                group: manifest.group,
                version: manifest.version,
            });
        }

        let resources = plugin.resources();
        let explicit_mcp = plugin.mcp_tools();
        if resources.is_empty() && explicit_mcp.is_empty() {
            return Err(PluginError::InvalidOperation(format!(
                "extension plugin '{}' must declare at least one ResourceSpec or McpToolBinding",
                manifest.id
            )));
        }
        let use_decoupled_mcp = !explicit_mcp.is_empty();
        let mut seen_resources = BTreeSet::new();
        let mut staged_routes = Vec::new();
        let mut staged_route_keys = BTreeSet::new();
        let mut staged_op_ids = BTreeSet::new();
        let mut staged_mcp: BTreeMap<
            String,
            (RegisteredMcpTool, OperationSpec, ResourceScope, bool),
        > = BTreeMap::new();

        for res in &resources {
            res.validate()?;
            if !seen_resources.insert(res.name.clone()) {
                return Err(PluginError::InvalidOperation(format!(
                    "plugin '{}' declares duplicate resource '{}'",
                    manifest.id, res.name
                )));
            }
            for op in &res.operations {
                let segments = op.validate(&res.name)?;
                if self.operation_ids.contains(&op.id) || !staged_op_ids.insert(op.id.clone()) {
                    return Err(PluginError::DuplicateRoute(format!(
                        "duplicate operation id '{}'",
                        op.id
                    )));
                }
                let normalized = normalized_route_pattern(&segments);
                let rkey = (
                    manifest.group.clone(),
                    manifest.version.clone(),
                    op.http_method,
                    normalized.clone(),
                );
                if self.route_keys.contains(&rkey) || !staged_route_keys.insert(rkey.clone()) {
                    return Err(PluginError::DuplicateRoute(format!(
                        "{} /{}/{}{}",
                        op.http_method.as_str(),
                        manifest.group,
                        manifest.version,
                        normalized
                    )));
                }
                let segment_weights: Vec<u8> = segments
                    .iter()
                    .map(|s| match s {
                        PathSegment::Static(_) => 3,
                        PathSegment::ParamAction { .. } => 2,
                        PathSegment::Param(_) => 1,
                    })
                    .collect();
                let total_weight = segment_weights.iter().map(|&w| w as usize).sum();
                staged_routes.push((
                    rkey,
                    RouteEntry {
                        group: manifest.group.clone(),
                        version: manifest.version.clone(),
                        scope: res.scope,
                        operation: op.clone(),
                        segments,
                        segment_weights,
                        total_weight,
                    },
                ));

                if !use_decoupled_mcp {
                    if let Some(spec) = &op.mcp_tool {
                        if self.mcp_tools.contains_key(&spec.name)
                            || staged_mcp.contains_key(&spec.name)
                        {
                            return Err(PluginError::DuplicateMcpTool(spec.name.clone()));
                        }
                        let binding = McpToolBinding::simple(op, res.scope, spec.clone());
                        let entry = RegisteredMcpTool {
                            plugin_id: manifest.id.clone(),
                            group: manifest.group.clone(),
                            version: manifest.version.clone(),
                            resource: res.name.clone(),
                            operation_id: op.id.clone(),
                            op: op.op,
                            spec: spec.clone(),
                            binding,
                        };
                        staged_mcp.insert(spec.name.clone(), (entry, op.clone(), res.scope, false));
                    }
                }
            }
        }

        if use_decoupled_mcp {
            for binding in explicit_mcp {
                binding.validate()?;
                if self.mcp_tools.contains_key(&binding.spec.name)
                    || staged_mcp.contains_key(&binding.spec.name)
                {
                    return Err(PluginError::DuplicateMcpTool(binding.spec.name.clone()));
                }
                if self.operation_ids.contains(&binding.operation_id)
                    || !staged_op_ids.insert(binding.operation_id.clone())
                {
                    return Err(PluginError::DuplicateRoute(format!(
                        "duplicate mcp operation id '{}'",
                        binding.operation_id
                    )));
                }
                let synthetic_op = OperationSpec {
                    id: binding.operation_id.clone(),
                    resource: binding.resource.clone(),
                    http_method: HttpVerb::Post,
                    path_template: format!("/mcp/{}", binding.spec.name),
                    op: binding.default_op,
                    summary: binding.spec.description.clone(),
                    mcp_tool: Some(binding.spec.clone()),
                };
                synthetic_op.validate(&binding.resource)?;
                let entry = RegisteredMcpTool {
                    plugin_id: manifest.id.clone(),
                    group: manifest.group.clone(),
                    version: manifest.version.clone(),
                    resource: binding.resource.clone(),
                    operation_id: binding.operation_id.clone(),
                    op: binding.default_op,
                    spec: binding.spec.clone(),
                    binding: binding.clone(),
                };
                staged_mcp.insert(
                    binding.spec.name.clone(),
                    (entry, synthetic_op, binding.scope, true),
                );
            }
        }

        // Commit all staged entries atomically only after full validation passes.
        let as_base: Arc<dyn RenaPlugin> = plugin.clone();
        self.plugins.insert(manifest.id, as_base);
        self.extensions.insert(gv.clone(), plugin.clone());
        self.resources_by_gv.insert(gv, resources);
        self.operation_ids.extend(staged_op_ids);
        for (rkey, route) in staged_routes {
            self.route_keys.insert(rkey);
            self.routes.push(route);
        }
        for (name, (meta, op, scope, decoupled)) in staged_mcp {
            self.mcp_tools
                .insert(name, (meta, plugin.clone(), op, scope, decoupled));
        }
        Ok(())
    }

    /// Returns inventory entries for all registered plugins (`Capability`, `Extension`, `Compat`).
    pub fn list_plugins(&self) -> Vec<PluginInventoryEntry> {
        self.plugins
            .values()
            .map(|plugin| {
                let manifest = plugin.manifest();
                let api_resources_count = self
                    .resources_by_gv
                    .get(&(manifest.group.clone(), manifest.version.clone()))
                    .map_or(0, Vec::len);
                PluginInventoryEntry {
                    manifest,
                    health: plugin.health(),
                    api_resources_count,
                }
            })
            .collect()
    }

    /// Lists all registered API groups and their supported versions for `GET /v1/api`.
    pub fn list_api_groups(&self) -> Vec<ApiGroupSummary> {
        let mut by_group: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (group, version) in self.extensions.keys() {
            by_group
                .entry(group.clone())
                .or_default()
                .push(version.clone());
        }
        by_group
            .into_iter()
            .map(|(group, mut versions)| {
                versions.sort_by_key(|b| std::cmp::Reverse(version_sort_key(b)));
                let preferred_version = versions.first().cloned().unwrap_or_default();
                ApiGroupSummary {
                    group,
                    versions,
                    preferred_version,
                }
            })
            .collect()
    }

    /// Returns the preferred (highest-ranked) version registered for `group`, matching `list_api_groups`.
    pub fn preferred_version(&self, group: &str) -> Option<String> {
        self.extensions
            .keys()
            .filter(|(g, _)| g == group)
            .map(|(_, v)| v)
            .min_by_key(|v| std::cmp::Reverse(version_sort_key(v)))
            .cloned()
    }

    /// Returns discovery metadata for a single `(group, version)` (`GET /v1/api/{group}/{version}`).
    pub fn discover_api_version(&self, group: &str, version: &str) -> Option<ApiVersionDiscovery> {
        let gv = (group.to_string(), version.to_string());
        let plugin = self.extensions.get(&gv)?;
        let resources = self.resources_by_gv.get(&gv)?.clone();
        Some(ApiVersionDiscovery {
            protocol: API_PROTOCOL_V1.to_string(),
            plugin_id: plugin.manifest().id,
            group: group.to_string(),
            version: version.to_string(),
            resources,
        })
    }

    /// Lists all dynamically registered MCP tools sorted deterministically by tool name.
    pub fn list_mcp_tools(&self) -> Vec<RegisteredMcpTool> {
        self.mcp_tools
            .values()
            .map(|(meta, _, _, _, _)| meta.clone())
            .collect()
    }

    /// Resolves an HTTP request to its target extension plugin, ranking static segments first.
    pub fn resolve_http(
        &self,
        group: &str,
        version: &str,
        method: HttpVerb,
        relative_path: &str,
        dataset_bound: bool,
    ) -> Option<ResolvedHttpRoute> {
        let plugin = self
            .extensions
            .get(&(group.to_string(), version.to_string()))?;
        let actual_segments = split_actual_path(relative_path)?;

        let mut best: Option<(&RouteEntry, BTreeMap<String, String>)> = None;
        for entry in &self.routes {
            if entry.group != group
                || entry.version != version
                || entry.operation.http_method != method
                || !entry.scope.allows(dataset_bound)
            {
                continue;
            }
            let Some(params) = match_parsed_segments(&entry.segments, &actual_segments) else {
                continue;
            };
            let replace = match &best {
                None => true,
                Some((cur, _)) => route_precedence(entry, cur).is_gt(),
            };
            if replace {
                best = Some((entry, params));
            }
        }

        let (entry, path_params) = best?;
        Some(ResolvedHttpRoute {
            plugin: plugin.clone(),
            group: group.to_string(),
            version: version.to_string(),
            scope: entry.scope,
            operation: entry.operation.clone(),
            path_params,
        })
    }

    /// Classifies the ACL operation tier for a registered GVR route (`None` if unregistered).
    pub fn classify_http_op(
        &self,
        group: &str,
        version: &str,
        method: HttpVerb,
        relative_path: &str,
        dataset_bound: bool,
    ) -> Option<ApiOp> {
        self.resolve_http(group, version, method, relative_path, dataset_bound)
            .map(|r| r.operation.op)
    }

    /// Resolves a registered MCP tool name to its owning extension plugin and operation metadata.
    pub fn resolve_mcp_tool(&self, tool_name: &str) -> Option<ResolvedMcpRoute> {
        let (meta, plugin, op, scope, decoupled) = self.mcp_tools.get(tool_name)?;
        Some(ResolvedMcpRoute {
            plugin: plugin.clone(),
            group: meta.group.clone(),
            version: meta.version.clone(),
            scope: *scope,
            operation: op.clone(),
            tool: meta.spec.clone(),
            binding: meta.binding.clone(),
            decoupled: *decoupled,
        })
    }

    /// Verifies that every plugin's declared `dependencies` match an installed plugin ID or capability.
    pub fn validate_dependencies(&self) -> PluginResult<()> {
        let mut provided: BTreeSet<String> = BTreeSet::new();
        for plugin in self.plugins.values() {
            let m = plugin.manifest();
            provided.insert(m.id);
            for cap in m.capabilities {
                provided.insert(cap);
            }
        }
        for plugin in self.plugins.values() {
            let m = plugin.manifest();
            for dep in &m.dependencies {
                if !provided.contains(dep) {
                    return Err(PluginError::MissingDependency {
                        plugin_id: m.id,
                        dependency: dep.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Returns manifest metadata for a registered plugin ID if present.
    pub fn get_manifest(&self, plugin_id: &str) -> Option<PluginManifest> {
        self.plugins.get(plugin_id).map(|p| p.manifest())
    }
}

fn normalized_route_pattern(segments: &[PathSegment]) -> String {
    if segments.is_empty() {
        return "/".to_string();
    }
    let mut out = String::new();
    for seg in segments {
        out.push('/');
        match seg {
            PathSegment::Static(s) => out.push_str(s),
            PathSegment::Param(_) => out.push_str("{*}"),
            PathSegment::ParamAction { action, .. } => {
                out.push_str("{*}:");
                out.push_str(action);
            }
        }
    }
    out
}

fn route_precedence(candidate: &RouteEntry, current: &RouteEntry) -> std::cmp::Ordering {
    candidate
        .total_weight
        .cmp(&current.total_weight)
        .then_with(|| candidate.segment_weights.cmp(&current.segment_weights))
        .then_with(|| current.operation.id.cmp(&candidate.operation.id))
}

fn version_sort_key(version: &str) -> (u64, u8, u64) {
    let rest = version.strip_prefix('v').unwrap_or("");
    let major_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    let major = rest[..major_len].parse::<u64>().unwrap_or(0);
    let suffix = &rest[major_len..];
    if suffix.is_empty() {
        (major, 2, 0)
    } else if let Some(b) = suffix.strip_prefix("beta") {
        (major, 1, b.parse::<u64>().unwrap_or(0))
    } else if let Some(a) = suffix.strip_prefix("alpha") {
        (major, 0, a.parse::<u64>().unwrap_or(0))
    } else {
        (major, 0, 0)
    }
}
