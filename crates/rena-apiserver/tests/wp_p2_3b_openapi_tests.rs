use axum::http::{header, HeaderMap, StatusCode};
use rena_apiserver::{router, ApiAuthenticator, ApiAuthorizer, ApiCallerIdentity, ApiServerState};
use rena_plugin_spi::{
    ApiExtensionPlugin, ApiOp, HttpVerb, McpToolSpec, OperationSpec, PluginHealth, PluginKind,
    PluginManifest, PluginRegistry, PluginRequest, PluginResponse, PluginResult, RenaPlugin,
    ResourceScope, ResourceSpec, PLUGIN_CONTRACT_V1,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::net::TcpListener;

struct CustomSpecPlugin;

impl RenaPlugin for CustomSpecPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.test.openapi".into(),
            group: "analytics".into(),
            version: "v2".into(),
            kind: PluginKind::Extension,
            summary: "Custom plugin used to verify zero-duplication OpenAPI 3.1.0 generation"
                .into(),
            capabilities: vec!["analytics".into()],
            dependencies: Vec::new(),
        }
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
    }
}

impl ApiExtensionPlugin for CustomSpecPlugin {
    fn resources(&self) -> Vec<ResourceSpec> {
        vec![
            ResourceSpec {
                name: "reports".into(),
                singular: "report".into(),
                scope: ResourceScope::Both,
                summary: "Dataset or default analytics reports".into(),
                subresources: vec!["run".into()],
                operations: vec![
                    OperationSpec {
                        id: "analytics.v2.reports.list".into(),
                        resource: "reports".into(),
                        http_method: HttpVerb::Get,
                        path_template: "/reports".into(),
                        op: ApiOp::Read,
                        summary: "List reports".into(),
                        mcp_tool: None,
                    },
                    OperationSpec {
                        id: "analytics.v2.reports.update".into(),
                        resource: "reports".into(),
                        http_method: HttpVerb::Put,
                        path_template: "/reports/{report_id}".into(),
                        op: ApiOp::Write,
                        summary: "Replace report".into(),
                        mcp_tool: Some(McpToolSpec {
                            name: "analytics_v2_reports_update".into(),
                            description: "Update report by id".into(),
                            input_schema: json!({
                                "type": "object",
                                "properties": { "report_id": { "type": "string" } },
                                "required": ["report_id"]
                            }),
                        }),
                    },
                    OperationSpec {
                        id: "analytics.v2.reports.delete".into(),
                        resource: "reports".into(),
                        http_method: HttpVerb::Delete,
                        path_template: "/reports/{report_id}".into(),
                        op: ApiOp::Admin,
                        summary: "Delete report".into(),
                        mcp_tool: None,
                    },
                ],
            },
            ResourceSpec {
                name: "cluster-info".into(),
                singular: "cluster-info".into(),
                scope: ResourceScope::Global,
                summary: "Cluster scoped status".into(),
                subresources: Vec::new(),
                operations: vec![OperationSpec {
                    id: "analytics.v2.cluster_info.get".into(),
                    resource: "cluster-info".into(),
                    http_method: HttpVerb::Post,
                    path_template: "/cluster-info/probe/{probe_id}".into(),
                    op: ApiOp::Read,
                    summary: "Trigger cluster probe".into(),
                    mcp_tool: None,
                }],
            },
            ResourceSpec {
                name: "snapshots".into(),
                singular: "snapshot".into(),
                scope: ResourceScope::Dataset,
                summary: "Dataset only snapshots".into(),
                subresources: Vec::new(),
                operations: vec![OperationSpec {
                    id: "analytics.v2.snapshots.create".into(),
                    resource: "snapshots".into(),
                    http_method: HttpVerb::Post,
                    path_template: "/snapshots".into(),
                    op: ApiOp::Write,
                    summary: "Create dataset snapshot".into(),
                    mcp_tool: None,
                }],
            },
        ]
    }

    fn handle(&self, _req: PluginRequest) -> PluginResult<PluginResponse> {
        Ok(PluginResponse::ok(json!({ "ok": true })))
    }
}

struct BearerTestAuth;

impl ApiAuthenticator for BearerTestAuth {
    fn authenticate(&self, headers: &HeaderMap) -> Result<ApiCallerIdentity, String> {
        let user = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or_else(|| "missing bearer".to_string())?;
        Ok(ApiCallerIdentity::agent("default", user))
    }
}

struct DiscoveryAcl;

impl ApiAuthorizer for DiscoveryAcl {
    fn authorize(&self, _tenant: &str, user: &str, _scope: &str, _op: ApiOp) -> bool {
        user == "reader"
    }

    fn authorize_discovery(&self, _tenant: &str, user: &str) -> bool {
        user == "reader"
    }
}

async fn spawn_gateway(state: ApiServerState) -> (String, tokio::task::JoinHandle<()>) {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[tokio::test]
async fn openapi_endpoint_generates_3_1_0_covering_gateway_and_all_plugin_ops() {
    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(CustomSpecPlugin)).unwrap();
    let state = ApiServerState::try_new(reg).unwrap();
    let (base, handle) = spawn_gateway(state).await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = client
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("application/json"),
        "expected json content-type, got {ct}"
    );
    let doc: Value = resp.json().await.unwrap();

    assert_eq!(doc["openapi"], "3.1.0");
    assert!(doc["info"]["title"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(doc["info"]["version"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));

    let paths = doc["paths"].as_object().expect("paths object");
    for (required_path, required_methods) in [
        ("/v1/health", vec!["get"]),
        ("/v1/plugins", vec!["get"]),
        ("/v1/openapi.json", vec!["get"]),
        ("/v1/api", vec!["get"]),
        ("/v1/api/{group}/{version}", vec!["get"]),
        ("/v1/datasets", vec!["get", "post"]),
        ("/v1/datasets/{dataset}", vec!["get", "delete"]),
        ("/v1/datasets/{dataset}/compact", vec!["post"]),
        ("/v1/datasets/{dataset}/backup", vec!["post"]),
        ("/mcp", vec!["post", "get", "delete"]),
    ] {
        let item = paths
            .get(required_path)
            .unwrap_or_else(|| panic!("missing builtin path {required_path}"));
        for m in required_methods {
            assert!(
                item.get(m).is_some(),
                "missing method {m} on builtin path {required_path}"
            );
        }
    }

    // Check every ResourceScope variant and unique operationIds + path parameters
    let scoped_update =
        &paths["/v1/api/analytics/v2/datasets/{dataset}/reports/{report_id}"]["put"];
    assert_eq!(scoped_update["operationId"], "analytics.v2.reports.update");
    assert_eq!(scoped_update["x-rena-api-op"], "write");
    assert_eq!(
        scoped_update["x-rena-mcp-tool"],
        "analytics_v2_reports_update"
    );
    let update_params: BTreeSet<&str> = scoped_update["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(update_params, BTreeSet::from(["dataset", "report_id"]));
    assert!(scoped_update.get("requestBody").is_some());

    // Scope::Both also exposes default-dataset shorthand and preferred-version single-v1 shortcut
    assert!(
        paths["/v1/api/analytics/v2/reports/{report_id}"]["put"].is_object(),
        "Scope::Both should expose shorthand path too"
    );
    assert_eq!(scoped_update["x-rena-preferred-route"], false);
    assert_eq!(scoped_update["x-rena-api-version"], "v2");

    let shortcut_update = &paths["/v1/datasets/{dataset}/analytics/reports/{report_id}"]["put"];
    assert_eq!(
        shortcut_update["operationId"],
        "analytics.v2.reports.update.shortcut"
    );
    assert_eq!(shortcut_update["x-rena-scope"], "dataset_shortcut");
    assert_eq!(shortcut_update["x-rena-preferred-route"], true);
    assert_eq!(shortcut_update["x-rena-api-version"], "v2");

    // Scope::Global exposes ONLY global path (NOT /datasets/{dataset}/... nor single-v1 shortcut)
    assert!(
        paths["/v1/api/analytics/v2/cluster-info/probe/{probe_id}"]["post"].is_object(),
        "Scope::Global should expose global path"
    );
    assert!(!paths
        .contains_key("/v1/api/analytics/v2/datasets/{dataset}/cluster-info/probe/{probe_id}"));
    assert!(!paths.contains_key("/v1/datasets/{dataset}/analytics/cluster-info/probe/{probe_id}"));

    // Scope::Dataset exposes explicit GVR path and single-v1 dataset shortcut (NOT default-dataset shorthand)
    assert!(
        paths["/v1/api/analytics/v2/datasets/{dataset}/snapshots"]["post"].is_object(),
        "Scope::Dataset should expose dataset-scoped path"
    );
    let shortcut_snapshot = &paths["/v1/datasets/{dataset}/analytics/snapshots"]["post"];
    assert_eq!(
        shortcut_snapshot["operationId"],
        "analytics.v2.snapshots.create.shortcut"
    );
    assert_eq!(shortcut_snapshot["x-rena-scope"], "dataset_shortcut");
    assert_eq!(shortcut_snapshot["x-rena-preferred-route"], true);
    assert_eq!(shortcut_snapshot["x-rena-api-version"], "v2");
    assert!(!paths.contains_key("/v1/api/analytics/v2/snapshots"));

    // Verify 100% operationId uniqueness and 100% plugin op coverage
    let mut seen_op_ids = BTreeSet::new();
    for (p, item) in paths {
        for (m, op) in item.as_object().unwrap() {
            if let Some(op_id) = op.get("operationId").and_then(Value::as_str) {
                assert!(
                    seen_op_ids.insert(op_id.to_string()),
                    "duplicate operationId {op_id} at {m} {p}"
                );
            }
        }
    }
    for expected_id in [
        "analytics.v2.reports.list",
        "analytics.v2.reports.update",
        "analytics.v2.reports.delete",
        "analytics.v2.cluster_info.get",
        "analytics.v2.snapshots.create",
    ] {
        assert!(
            seen_op_ids.contains(expected_id),
            "missing plugin operationId {expected_id}"
        );
    }

    handle.abort();
}

#[tokio::test]
async fn openapi_endpoint_enforces_discovery_auth_and_acl() {
    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(CustomSpecPlugin)).unwrap();
    let state = ApiServerState::try_new(reg)
        .unwrap()
        .with_authenticator(Some(Arc::new(BearerTestAuth)))
        .with_authorizer(Some(Arc::new(DiscoveryAcl)));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let unauth = client
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let denied = client
        .get(format!("{base}/v1/openapi.json"))
        .bearer_auth("stranger")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let ok = client
        .get(format!("{base}/v1/openapi.json"))
        .bearer_auth("reader")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let doc: Value = ok.json().await.unwrap();
    assert_eq!(doc["openapi"], "3.1.0");

    handle.abort();
}

#[tokio::test]
async fn openapi_shortcut_only_emits_preferred_version_for_multi_version_group() {
    struct AnalyticsV1Legacy;
    impl RenaPlugin for AnalyticsV1Legacy {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: "rena.test.analytics.v1".into(),
                group: "analytics".into(),
                version: "v1".into(),
                kind: PluginKind::Extension,
                summary: "Legacy v1 analytics".into(),
                capabilities: vec![],
                dependencies: vec![],
            }
        }
    }
    impl ApiExtensionPlugin for AnalyticsV1Legacy {
        fn resources(&self) -> Vec<ResourceSpec> {
            vec![ResourceSpec {
                name: "legacy".into(),
                singular: "legacy".into(),
                scope: ResourceScope::Dataset,
                summary: "Legacy endpoint".into(),
                subresources: vec![],
                operations: vec![OperationSpec {
                    id: "analytics.v1.legacy.get".into(),
                    resource: "legacy".into(),
                    http_method: HttpVerb::Get,
                    path_template: "/legacy".into(),
                    op: ApiOp::Read,
                    summary: "Get legacy".into(),
                    mcp_tool: None,
                }],
            }]
        }

        fn handle(&self, _req: PluginRequest) -> PluginResult<PluginResponse> {
            Ok(PluginResponse::ok(json!({ "ok": true })))
        }
    }

    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(AnalyticsV1Legacy)).unwrap();
    reg.register_extension(Arc::new(CustomSpecPlugin)).unwrap();
    let state = ApiServerState::try_new(reg).unwrap();
    let (base, handle) = spawn_gateway(state).await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let doc: Value = client
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let paths = doc["paths"].as_object().unwrap();

    assert!(paths.contains_key("/v1/datasets/{dataset}/analytics/snapshots"));
    assert!(paths.contains_key("/v1/api/analytics/v1/datasets/{dataset}/legacy"));
    assert!(!paths.contains_key("/v1/datasets/{dataset}/analytics/legacy"));
    assert_eq!(
        paths["/v1/api/analytics/v1/datasets/{dataset}/legacy"]["get"]["x-rena-preferred-route"],
        false
    );

    handle.abort();
}
