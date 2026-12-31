use crate::state::ApiServerState;
use rena_plugin_spi::{HttpVerb, ResourceScope, API_PROTOCOL_V1, PLUGIN_CONTRACT_V1};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// Dynamically builds an OpenAPI 3.1.0 specification from gateway state and `PluginRegistry`.
pub fn build_openapi_document(state: &ApiServerState) -> Value {
    let mut paths: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();

    for spec in BUILTIN_ROUTES {
        let mut extra = Map::new();
        if let Some(op_tier) = spec.api_op {
            extra.insert("x-rena-api-op".into(), Value::String(op_tier.into()));
        }
        let op_obj = build_operation(
            spec.op_id,
            spec.summary,
            spec.tag,
            spec.path,
            spec.has_body,
            extra,
        );
        paths
            .entry(spec.path.to_string())
            .or_default()
            .insert(spec.method.to_string(), op_obj);
    }

    let preferred_versions: BTreeMap<String, String> = state
        .list_api_groups()
        .into_iter()
        .map(|summary| (summary.group, summary.preferred_version))
        .collect();

    for disc in state.list_api_discoveries() {
        let tag = format!("{}/{}", disc.group, disc.version);
        let is_preferred_shortcut_version = preferred_versions
            .get(&disc.group)
            .is_some_and(|v| v == &disc.version)
            && !matches!(disc.group.as_str(), "compact" | "backup");
        for res in &disc.resources {
            for op in &res.operations {
                let method = op.http_method.as_str().to_ascii_lowercase();
                let has_body = matches!(
                    op.http_method,
                    HttpVerb::Post | HttpVerb::Put | HttpVerb::Patch
                );
                let api_op_str = serde_json::to_value(op.op)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "read".into());

                let unscoped = join_gvr_path(
                    &format!("/v1/api/{}/{}", disc.group, disc.version),
                    &op.path_template,
                );
                let scoped = join_gvr_path(
                    &format!(
                        "/v1/api/{}/{}/datasets/{{dataset}}",
                        disc.group, disc.version
                    ),
                    &op.path_template,
                );
                let shortcut = join_gvr_path(
                    &format!("/v1/datasets/{{dataset}}/{}", disc.group),
                    &op.path_template,
                );

                let variants: Vec<(String, String, &str, bool)> = match res.scope {
                    ResourceScope::Global => vec![(unscoped, op.id.clone(), "global", false)],
                    ResourceScope::Dataset => {
                        let mut out = vec![(scoped, op.id.clone(), "dataset", false)];
                        if is_preferred_shortcut_version {
                            out.push((
                                shortcut,
                                format!("{}.shortcut", op.id),
                                "dataset_shortcut",
                                true,
                            ));
                        }
                        out
                    }
                    ResourceScope::Both => {
                        let mut out = vec![
                            (scoped, op.id.clone(), "dataset", false),
                            (
                                unscoped,
                                format!("{}.default_dataset", op.id),
                                "default_dataset",
                                false,
                            ),
                        ];
                        if is_preferred_shortcut_version {
                            out.push((
                                shortcut,
                                format!("{}.shortcut", op.id),
                                "dataset_shortcut",
                                true,
                            ));
                        }
                        out
                    }
                };

                for (full_path, op_id, scope_variant, is_preferred_route) in variants {
                    let mut extra = Map::new();
                    extra.insert("x-rena-api-op".into(), Value::String(api_op_str.clone()));
                    extra.insert(
                        "x-rena-plugin-id".into(),
                        Value::String(disc.plugin_id.clone()),
                    );
                    extra.insert("x-rena-resource".into(), Value::String(res.name.clone()));
                    extra.insert("x-rena-scope".into(), Value::String(scope_variant.into()));
                    extra.insert(
                        "x-rena-preferred-route".into(),
                        Value::Bool(is_preferred_route),
                    );
                    extra.insert(
                        "x-rena-api-version".into(),
                        Value::String(disc.version.clone()),
                    );
                    if let Some(mcp) = &op.mcp_tool {
                        extra.insert("x-rena-mcp-tool".into(), Value::String(mcp.name.clone()));
                    }
                    let op_obj =
                        build_operation(&op_id, &op.summary, &tag, &full_path, has_body, extra);
                    paths
                        .entry(full_path)
                        .or_default()
                        .insert(method.clone(), op_obj);
                }
            }
        }
    }

    let plugins: Vec<Value> = state
        .list_plugins()
        .into_iter()
        .map(|entry| {
            json!({
                "id": entry.manifest.id,
                "group": entry.manifest.group,
                "version": entry.manifest.version,
                "kind": entry.manifest.kind,
                "api_resources_count": entry.api_resources_count,
            })
        })
        .collect();

    let mcp_tools: Vec<Value> = state
        .list_mcp_tools()
        .into_iter()
        .map(|t| {
            json!({
                "name": t.spec.name,
                "operation_id": t.operation_id,
                "op": t.op,
                "min_profile": t.binding.min_profile,
                "input_schema": t.spec.input_schema,
            })
        })
        .collect();

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Rena Living Ontology Gateway API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Dynamically generated OpenAPI 3.1.0 specification derived from ApiServerState and PluginRegistry",
        },
        "paths": paths,
        "components": {
            "securitySchemes": {
                "basicAuth": {
                    "type": "http",
                    "scheme": "basic",
                }
            }
        },
        "x-rena-protocol": API_PROTOCOL_V1,
        "x-rena-contract": PLUGIN_CONTRACT_V1,
        "x-rena-plugins": plugins,
        "x-rena-mcp": {
            "endpoint": "/mcp",
            "tools": mcp_tools,
        },
    })
}

struct BuiltinRouteSpec {
    path: &'static str,
    method: &'static str,
    op_id: &'static str,
    summary: &'static str,
    tag: &'static str,
    has_body: bool,
    api_op: Option<&'static str>,
}

const fn builtin(
    path: &'static str,
    method: &'static str,
    op_id: &'static str,
    summary: &'static str,
    tag: &'static str,
    has_body: bool,
    api_op: Option<&'static str>,
) -> BuiltinRouteSpec {
    BuiltinRouteSpec {
        path,
        method,
        op_id,
        summary,
        tag,
        has_body,
        api_op,
    }
}

const BUILTIN_ROUTES: &[BuiltinRouteSpec] = &[
    builtin(
        "/v1/health",
        "get",
        "gateway.v1.health",
        "Gateway and registered plugin health summary",
        "gateway",
        false,
        None,
    ),
    builtin(
        "/v1/plugins",
        "get",
        "gateway.v1.plugins.list",
        "List registered Capability, Extension, and Compat plugins",
        "discovery",
        false,
        Some("read"),
    ),
    builtin(
        "/v1/openapi.json",
        "get",
        "gateway.v1.openapi",
        "Dynamically generated OpenAPI 3.1.0 gateway and plugin specification",
        "discovery",
        false,
        Some("read"),
    ),
    builtin(
        "/v1/api",
        "get",
        "gateway.v1.api.groups",
        "List registered extension API groups and versions",
        "discovery",
        false,
        Some("read"),
    ),
    builtin(
        "/v1/api/{group}/{version}",
        "get",
        "gateway.v1.api.discover",
        "Discover resources and operations exposed by a plugin group/version",
        "discovery",
        false,
        Some("read"),
    ),
    builtin(
        "/v1/datasets",
        "get",
        "gateway.v1.datasets.list",
        "List managed datasets visible in DatasetAdminPort",
        "datasets",
        false,
        Some("read"),
    ),
    builtin(
        "/v1/datasets",
        "post",
        "gateway.v1.datasets.create",
        "Create a managed dataset",
        "datasets",
        true,
        Some("admin"),
    ),
    builtin(
        "/v1/datasets/{dataset}",
        "get",
        "gateway.v1.datasets.get",
        "Fetch managed dataset metadata",
        "datasets",
        false,
        Some("read"),
    ),
    builtin(
        "/v1/datasets/{dataset}",
        "delete",
        "gateway.v1.datasets.delete",
        "Delete a managed dataset",
        "datasets",
        false,
        Some("admin"),
    ),
    builtin(
        "/v1/datasets/{dataset}/compact",
        "post",
        "gateway.v1.datasets.compact",
        "Trigger managed dataset compaction",
        "datasets",
        false,
        Some("admin"),
    ),
    builtin(
        "/v1/datasets/{dataset}/backup",
        "post",
        "gateway.v1.datasets.backup",
        "Create a managed dataset backup archive",
        "datasets",
        true,
        Some("admin"),
    ),
    builtin(
        "/mcp",
        "post",
        "gateway.v1.mcp.call",
        "Unified Streamable HTTP MCP JSON-RPC endpoint",
        "mcp",
        true,
        Some("read"),
    ),
    builtin(
        "/mcp",
        "get",
        "gateway.v1.mcp.sse",
        "Unified Streamable HTTP MCP SSE stream endpoint",
        "mcp",
        false,
        Some("read"),
    ),
    builtin(
        "/mcp",
        "delete",
        "gateway.v1.mcp.session_close",
        "Terminate Unified Streamable HTTP MCP session",
        "mcp",
        false,
        Some("read"),
    ),
];

fn join_gvr_path(prefix: &str, path_template: &str) -> String {
    if path_template == "/" || path_template.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}{path_template}")
    }
}

fn extract_path_params(path: &str) -> Vec<Value> {
    let mut params = Vec::new();
    for seg in path.split('/') {
        if let Some(name) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            if !name.is_empty() {
                params.push(json!({
                    "name": name,
                    "in": "path",
                    "required": true,
                    "schema": { "type": "string" },
                }));
            }
        }
    }
    params
}

fn build_operation(
    operation_id: &str,
    summary: &str,
    tag: &str,
    full_path: &str,
    has_body: bool,
    extra: Map<String, Value>,
) -> Value {
    let mut map = Map::new();
    map.insert("operationId".into(), Value::String(operation_id.into()));
    map.insert("summary".into(), Value::String(summary.into()));
    map.insert("tags".into(), json!([tag]));
    let params = extract_path_params(full_path);
    if !params.is_empty() {
        map.insert("parameters".into(), Value::Array(params));
    }
    if has_body {
        map.insert(
            "requestBody".into(),
            json!({
                "required": false,
                "content": {
                    "application/json": {
                        "schema": { "type": "object" }
                    }
                }
            }),
        );
    }
    map.insert(
        "responses".into(),
        json!({
            "200": {
                "description": "Success",
                "content": {
                    "application/json": {
                        "schema": { "type": "object" }
                    }
                }
            },
            "400": { "description": "Bad Request" },
            "401": { "description": "Unauthorized" },
            "403": { "description": "Forbidden" },
            "404": { "description": "Not Found" },
            "409": { "description": "Conflict" }
        }),
    );
    for (k, v) in extra {
        map.insert(k, v);
    }
    Value::Object(map)
}
