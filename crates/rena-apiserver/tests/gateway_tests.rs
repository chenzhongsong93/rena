use axum::http::{header, HeaderMap, StatusCode};
use rena_apiserver::{router, ApiAuthenticator, ApiAuthorizer, ApiCallerIdentity, ApiServerState};
use rena_plugin_spi::{
    ApiExtensionPlugin, ApiOp, BackupDatasetRequest, CreateDatasetRequest, DatasetAdminPort,
    DatasetOpReceipt, DatasetRecord, HttpVerb, McpToolSpec, OperationSpec, PluginError,
    PluginHealth, PluginKind, PluginManifest, PluginRegistry, PluginRequest, PluginResponse,
    PluginResult, RenaPlugin, ResourceScope, ResourceSpec, PLUGIN_CONTRACT_V1,
};
use rmcp::model::{CallToolRequestParams, ClientConfig, ErrorCode};
use rmcp::service::ServiceError;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use tokio::net::TcpListener;

struct DummyCapability;

impl RenaPlugin for DummyCapability {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.cap.demo".into(),
            group: "demo".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Demo capability plugin".into(),
            capabilities: vec!["demo-cap".into()],
            dependencies: Vec::new(),
        }
    }
}

struct DemoExtension;

impl RenaPlugin for DemoExtension {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.ext.demo".into(),
            group: "demo".into(),
            version: "v1".into(),
            kind: PluginKind::Extension,
            summary: "Demo extension plugin".into(),
            capabilities: vec!["demo-ext".into()],
            dependencies: vec!["demo-cap".into()],
        }
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
    }
}

impl ApiExtensionPlugin for DemoExtension {
    fn resources(&self) -> Vec<ResourceSpec> {
        vec![ResourceSpec {
            name: "items".into(),
            singular: "item".into(),
            scope: ResourceScope::Both,
            summary: "Demo items".into(),
            subresources: vec!["action".into()],
            operations: vec![
                OperationSpec {
                    id: "demo.v1.items.list".into(),
                    resource: "items".into(),
                    http_method: HttpVerb::Get,
                    path_template: "/items".into(),
                    op: ApiOp::Read,
                    summary: "List items".into(),
                    mcp_tool: Some(McpToolSpec {
                        name: "demo_v1_items_list".into(),
                        description: "List demo items".into(),
                        input_schema: json!({
                            "type": "object",
                            "properties": { "dataset": { "type": "string" } },
                        }),
                    }),
                },
                OperationSpec {
                    id: "demo.v1.items.create".into(),
                    resource: "items".into(),
                    http_method: HttpVerb::Post,
                    path_template: "/items".into(),
                    op: ApiOp::Write,
                    summary: "Create item".into(),
                    mcp_tool: Some(McpToolSpec {
                        name: "demo_v1_items_create".into(),
                        description: "Create demo item with structured payload".into(),
                        input_schema: json!({
                            "type": "object",
                            "properties": {
                                "dataset": { "type": "string" },
                                "name": { "type": "string" },
                                "nested": {
                                    "type": "object",
                                    "properties": {
                                        "count": { "type": "integer" },
                                        "flag": { "type": "boolean" }
                                    }
                                }
                            },
                            "required": ["name"]
                        }),
                    }),
                },
                OperationSpec {
                    id: "demo.v1.items.conflict".into(),
                    resource: "items".into(),
                    http_method: HttpVerb::Post,
                    path_template: "/items/{item_id}/conflict".into(),
                    op: ApiOp::Write,
                    summary: "Trigger conflict".into(),
                    mcp_tool: Some(McpToolSpec {
                        name: "demo_v1_items_conflict".into(),
                        description: "Simulate CAS conflict".into(),
                        input_schema: json!({
                            "type": "object",
                            "properties": {
                                "dataset": { "type": "string" },
                                "item_id": { "type": "string" }
                            },
                            "required": ["item_id"]
                        }),
                    }),
                },
            ],
        }]
    }

    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
        match req.operation_id.as_str() {
            "demo.v1.items.list" => Ok(PluginResponse::ok(json!({
                "dataset": req.dataset.unwrap_or_else(|| "default".into()),
                "query": req.query_params,
                "user": req.caller.user,
            }))),
            "demo.v1.items.create" => Ok(PluginResponse::created(json!({
                "dataset": req.dataset.unwrap_or_else(|| "default".into()),
                "body": req.body,
                "transport": req.transport,
            }))),
            "demo.v1.items.conflict" => Err(PluginError::Conflict(format!(
                "stale head on item '{}'",
                req.path_params.get("item_id").cloned().unwrap_or_default()
            ))),
            other => Err(PluginError::NotFound(other.into())),
        }
    }
}

struct HeaderBearerAuth;

impl ApiAuthenticator for HeaderBearerAuth {
    fn authenticate(&self, headers: &HeaderMap) -> Result<ApiCallerIdentity, String> {
        let raw = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "missing authorization".to_string())?;
        let user = raw
            .strip_prefix("Bearer ")
            .ok_or_else(|| "expected Bearer token".to_string())?;
        if user.is_empty() {
            return Err("empty user".into());
        }
        Ok(ApiCallerIdentity::agent("default", user))
    }
}

struct DatasetAcl;

impl ApiAuthorizer for DatasetAcl {
    fn authorize(&self, _tenant: &str, user: &str, dataset: &str, op: ApiOp) -> bool {
        match user {
            "admin" => true,
            "alice" => dataset == "public" && matches!(op, ApiOp::Read | ApiOp::Write),
            "bob" => dataset == "secret" && op == ApiOp::Read,
            _ => false,
        }
    }

    fn authorize_discovery(&self, _tenant: &str, user: &str) -> bool {
        matches!(user, "alice" | "bob")
    }
}

fn ensure_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

async fn spawn_gateway(state: ApiServerState) -> (String, tokio::task::JoinHandle<()>) {
    ensure_no_proxy();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let app = router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

fn build_demo_registry() -> PluginRegistry {
    let mut reg = PluginRegistry::new();
    reg.register_plugin(Arc::new(DummyCapability)).unwrap();
    reg.register_extension(Arc::new(DemoExtension)).unwrap();
    reg
}

#[tokio::test]
async fn open_gateway_discovery_gvr_and_mcp_structured_calls() {
    let state = ApiServerState::try_new(build_demo_registry()).expect("valid registry");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let health: Value = client
        .get(format!("{base}/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["plugins_total"], 2);
    assert_eq!(health["plugins_ready"], 2);

    let plugins: Value = client
        .get(format!("{base}/v1/plugins"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plugins["contract"], "rena-plugin/1");
    assert_eq!(plugins["plugins"].as_array().unwrap().len(), 2);

    let groups: Value = client
        .get(format!("{base}/v1/api"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(groups["groups"][0]["group"], "demo");
    assert_eq!(groups["groups"][0]["preferred_version"], "v1");

    let disc: Value = client
        .get(format!("{base}/v1/api/demo/v1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disc["plugin_id"], "rena.ext.demo");
    assert_eq!(disc["resources"][0]["name"], "items");

    // Global route + query decoding
    let list_global: Value = client
        .get(format!("{base}/v1/api/demo/v1/items?filter=foo+bar"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_global["dataset"], "default");
    assert_eq!(list_global["query"]["filter"], "foo bar");

    // Dataset-bound create (201)
    let resp = client
        .post(format!("{base}/v1/api/demo/v1/datasets/novel_1/items"))
        .json(&json!({"name": "hero", "nested": {"count": 3, "flag": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created: Value = resp.json().await.unwrap();
    assert_eq!(created["dataset"], "novel_1");
    assert_eq!(created["body"]["nested"]["count"], 3);

    // Invalid JSON -> 400 INVALID_JSON
    let bad_json = client
        .post(format!("{base}/v1/api/demo/v1/items"))
        .header(header::CONTENT_TYPE, "application/json")
        .body("{not-valid")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);
    let bad_body: Value = bad_json.json().await.unwrap();
    assert_eq!(bad_body["error"]["code"], "INVALID_JSON");

    // Conflict -> 409 CONFLICT
    let conflict = client
        .post(format!("{base}/v1/api/demo/v1/items/abc/conflict"))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let conflict_body: Value = conflict.json().await.unwrap();
    assert_eq!(conflict_body["error"]["code"], "CONFLICT");

    // Unknown GVR -> 404 NOT_FOUND JSON envelope
    let not_found = client
        .get(format!("{base}/v1/api/unknown/v1/items"))
        .send()
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
    let nf_body: Value = not_found.json().await.unwrap();
    assert_eq!(nf_body["error"]["code"], "NOT_FOUND");

    // Legacy /scopes/ route must be gone (404)
    let legacy_scope = client
        .get(format!("{base}/v1/api/demo/v1/scopes/novel_1/items"))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_scope.status(), StatusCode::NOT_FOUND);

    // Official rmcp client against /mcp
    let transport = StreamableHttpClientTransport::from_uri(format!("{base}/mcp"));
    let mcp = ClientConfig::default()
        .serve(transport)
        .await
        .expect("mcp initialize");
    let tools = mcp.list_tools(None).await.expect("list_tools").tools;
    assert_eq!(tools.len(), 3);

    let call = mcp
        .call_tool(
            CallToolRequestParams::new("demo_v1_items_create").with_arguments(
                json!({
                    "dataset": "mcp_ds",
                    "name": "clue",
                    "nested": { "count": 7, "flag": false }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .expect("call_tool");
    assert_eq!(call.is_error, Some(false));
    let structured = call.structured_content.expect("structured_content");
    assert_eq!(structured["dataset"], "mcp_ds");
    assert_eq!(structured["body"]["nested"]["count"], 7);

    let err_call = mcp
        .call_tool(
            CallToolRequestParams::new("demo_v1_items_conflict")
                .with_arguments(json!({ "item_id": "row-9" }).as_object().unwrap().clone()),
        )
        .await
        .expect("plugin conflict maps to CallToolResult error");
    assert_eq!(err_call.is_error, Some(true));
    assert_eq!(
        err_call.structured_content.unwrap()["error"]["code"],
        "CONFLICT"
    );

    let unknown = mcp
        .call_tool(CallToolRequestParams::new("nonexistent_tool"))
        .await
        .expect_err("unknown tool rejected");
    assert!(matches!(
        unknown,
        ServiceError::McpError(e) if e.code == ErrorCode::INVALID_PARAMS
    ));

    let _ = mcp.cancel().await;
    handle.abort();
}

#[tokio::test]
async fn auth_and_acl_fail_closed_across_http_and_mcp() {
    let state = ApiServerState::try_new(build_demo_registry())
        .unwrap()
        .with_authenticator(Some(Arc::new(HeaderBearerAuth)))
        .with_authorizer(Some(Arc::new(DatasetAcl)));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // /v1/health stays exempt
    assert_eq!(
        client
            .get(format!("{base}/v1/health"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Unauthenticated requests -> 401 + WWW-Authenticate
    for path in ["/v1/plugins", "/v1/api", "/v1/api/demo/v1/items", "/mcp"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "path {path}");
        assert!(resp.headers().contains_key(header::WWW_AUTHENTICATE));
    }

    // Authenticated eve (zero ACL grants) -> 403 fail-closed everywhere
    for path in ["/v1/plugins", "/v1/api/demo/v1/items"] {
        let resp = client
            .get(format!("{base}{path}"))
            .header(header::AUTHORIZATION, "Bearer eve")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "eve {path}");
    }

    // Malformed /v1/api/demo//v1 -> 403 fail-closed
    let malformed = client
        .get(format!("{base}/v1/api/demo//v1"))
        .header(header::AUTHORIZATION, "Bearer alice")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::FORBIDDEN);

    // Alice can read/write public, forbidden on secret and global default
    assert_eq!(
        client
            .post(format!("{base}/v1/api/demo/v1/datasets/public/items"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .json(&json!({"name": "ok"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/api/demo/v1/datasets/secret/items"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/api/demo/v1/items"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Bob can read secret, forbidden to write secret
    assert_eq!(
        client
            .get(format!("{base}/v1/api/demo/v1/datasets/secret/items"))
            .header(header::AUTHORIZATION, "Bearer bob")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let bob_write = client
        .post(format!("{base}/v1/api/demo/v1/datasets/secret/items"))
        .header(header::AUTHORIZATION, "Bearer bob")
        .json(&json!({"name": "no"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bob_write.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        bob_write.json::<Value>().await.unwrap()["error"]["code"],
        "FORBIDDEN"
    );

    // Authenticated MCP client (Alice) can write public via MCP, but denied on secret via MCP
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header("alice");
    let mcp = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .expect("alice mcp connect");
    let ok_call = mcp
        .call_tool(
            CallToolRequestParams::new("demo_v1_items_create").with_arguments(
                json!({"dataset": "public", "name": "ok"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("alice mcp public");
    assert_eq!(ok_call.is_error, Some(false));

    let denied_call = mcp
        .call_tool(
            CallToolRequestParams::new("demo_v1_items_list")
                .with_arguments(json!({"dataset": "secret"}).as_object().unwrap().clone()),
        )
        .await
        .expect("alice mcp secret error result");
    assert_eq!(denied_call.is_error, Some(true));
    assert_eq!(
        denied_call.structured_content.unwrap()["error"]["code"],
        "FORBIDDEN"
    );

    let _ = mcp.cancel().await;
    handle.abort();
}

struct MockDatasetAdmin {
    records: RwLock<BTreeMap<String, DatasetRecord>>,
}

impl MockDatasetAdmin {
    fn with_defaults() -> Self {
        let mut map = BTreeMap::new();
        for name in ["default", "public", "secret"] {
            map.insert(
                name.to_string(),
                DatasetRecord {
                    name: name.to_string(),
                    db_type: "mem".to_string(),
                    union_default_graph: false,
                    active_branches: Vec::new(),
                    created_at: 1_700_000_000_000,
                },
            );
        }
        Self {
            records: RwLock::new(map),
        }
    }
}

impl DatasetAdminPort for MockDatasetAdmin {
    fn default_dataset(&self) -> &str {
        "default"
    }

    fn exists(&self, dataset: &str) -> bool {
        self.records.read().unwrap().contains_key(dataset)
    }

    fn list(&self) -> PluginResult<Vec<DatasetRecord>> {
        Ok(self.records.read().unwrap().values().cloned().collect())
    }

    fn get(&self, dataset: &str) -> PluginResult<DatasetRecord> {
        self.records
            .read()
            .unwrap()
            .get(dataset)
            .cloned()
            .ok_or_else(|| PluginError::NotFound(format!("dataset '{dataset}' not found")))
    }

    fn create(&self, req: CreateDatasetRequest) -> PluginResult<DatasetRecord> {
        if req.name.is_empty() || req.name.contains('/') || req.name.contains("..") {
            return Err(PluginError::BadRequest("invalid dataset name".into()));
        }
        let mut guard = self.records.write().unwrap();
        if guard.contains_key(&req.name) {
            return Err(PluginError::Conflict(format!(
                "dataset '{}' exists",
                req.name
            )));
        }
        let rec = DatasetRecord {
            name: req.name.clone(),
            db_type: req.db_type.unwrap_or_else(|| "mem".into()),
            union_default_graph: req.union_default_graph.unwrap_or(false),
            active_branches: Vec::new(),
            created_at: 1_700_000_000_001,
        };
        guard.insert(req.name, rec.clone());
        Ok(rec)
    }

    fn delete(&self, dataset: &str) -> PluginResult<DatasetOpReceipt> {
        let removed = self.records.write().unwrap().remove(dataset);
        if removed.is_none() {
            return Err(PluginError::NotFound(format!(
                "dataset '{dataset}' not found"
            )));
        }
        Ok(DatasetOpReceipt {
            dataset: dataset.into(),
            operation: "delete".into(),
            status: "ok".into(),
            details: Value::Null,
        })
    }

    fn compact(&self, dataset: &str) -> PluginResult<DatasetOpReceipt> {
        if !self.exists(dataset) {
            return Err(PluginError::NotFound(format!(
                "dataset '{dataset}' not found"
            )));
        }
        Ok(DatasetOpReceipt {
            dataset: dataset.into(),
            operation: "compact".into(),
            status: "ok".into(),
            details: json!({"compacted": true}),
        })
    }

    fn backup(&self, dataset: &str, req: BackupDatasetRequest) -> PluginResult<DatasetOpReceipt> {
        if !self.exists(dataset) {
            return Err(PluginError::NotFound(format!(
                "dataset '{dataset}' not found"
            )));
        }
        Ok(DatasetOpReceipt {
            dataset: dataset.into(),
            operation: "backup".into(),
            status: "ok".into(),
            details: json!({"filename": req.filename.unwrap_or_else(|| format!("{dataset}-snap.nq"))}),
        })
    }
}

#[tokio::test]
async fn native_v1_datasets_crud_mcp_and_fail_closed_404() {
    let admin = Arc::new(MockDatasetAdmin::with_defaults());
    let state = ApiServerState::try_new(build_demo_registry())
        .unwrap()
        .with_dataset_admin(Some(admin));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Missing dataset on GVR must fail-closed 404 (no silent fallback)
    let missing_gvr = client
        .get(format!("{base}/v1/api/demo/v1/datasets/nonexistent/items"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_gvr.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        missing_gvr.json::<Value>().await.unwrap()["error"]["code"],
        "NOT_FOUND"
    );

    // Legacy /scopes/ rejected
    let legacy = client
        .get(format!("{base}/v1/api/demo/v1/scopes/default/items"))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::NOT_FOUND);

    // /v1/datasets CRUD + compact + backup
    let created = client
        .post(format!("{base}/v1/datasets"))
        .json(&json!({"name": "world_alpha", "db_type": "tdb2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(
        created.json::<Value>().await.unwrap()["name"],
        "world_alpha"
    );

    let fetched = client
        .get(format!("{base}/v1/datasets/world_alpha"))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), StatusCode::OK);

    let compact = client
        .post(format!("{base}/v1/datasets/world_alpha/compact"))
        .send()
        .await
        .unwrap();
    assert_eq!(compact.status(), StatusCode::OK);
    assert_eq!(
        compact.json::<Value>().await.unwrap()["operation"],
        "compact"
    );

    let backup = client
        .post(format!("{base}/v1/datasets/world_alpha/backup"))
        .json(&json!({"filename": "manual.nq"}))
        .send()
        .await
        .unwrap();
    assert_eq!(backup.status(), StatusCode::OK);
    assert_eq!(
        backup.json::<Value>().await.unwrap()["details"]["filename"],
        "manual.nq"
    );

    // Existing registered dataset routes succeed
    let hit = client
        .get(format!("{base}/v1/api/demo/v1/datasets/world_alpha/items"))
        .send()
        .await
        .unwrap();
    assert_eq!(hit.status(), StatusCode::OK);

    // MCP includes 3 demo + 1 converged world_dataset = 4 tools, and fail-closes missing dataset
    let transport = StreamableHttpClientTransport::from_uri(format!("{base}/mcp"));
    let mcp = ClientConfig::default().serve(transport).await.expect("mcp");
    let tools = mcp.list_tools(None).await.expect("tools").tools;
    assert_eq!(tools.len(), 4);

    let mcp_missing = mcp
        .call_tool(
            CallToolRequestParams::new("demo_v1_items_list")
                .with_arguments(json!({"dataset": "ghost_ds"}).as_object().unwrap().clone()),
        )
        .await
        .expect("call_tool result");
    assert_eq!(mcp_missing.is_error, Some(true));
    assert_eq!(
        mcp_missing.structured_content.unwrap()["error"]["code"],
        "NOT_FOUND"
    );

    let mcp_create = mcp
        .call_tool(
            CallToolRequestParams::new("world_dataset").with_arguments(
                json!({"action": "create", "name": "mcp_created"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("mcp create");
    assert_eq!(mcp_create.is_error, Some(false));

    let mcp_delete = mcp
        .call_tool(
            CallToolRequestParams::new("world_dataset").with_arguments(
                json!({"action": "delete", "dataset": "mcp_created"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("mcp delete");
    assert_eq!(mcp_delete.is_error, Some(false));

    // Deleting `default` causes shorthand `/v1/api/demo/v1/items` to fail-closed 404
    let del_default = client
        .delete(format!("{base}/v1/datasets/default"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_default.status(), StatusCode::OK);

    let shorthand_after_del = client
        .get(format!("{base}/v1/api/demo/v1/items"))
        .send()
        .await
        .unwrap();
    assert_eq!(shorthand_after_del.status(), StatusCode::NOT_FOUND);

    let _ = mcp.cancel().await;
    handle.abort();
}

#[tokio::test]
async fn native_v1_datasets_acl_filtering_and_admin_tiers() {
    let admin = Arc::new(MockDatasetAdmin::with_defaults());
    let state = ApiServerState::try_new(build_demo_registry())
        .unwrap()
        .with_dataset_admin(Some(admin))
        .with_authenticator(Some(Arc::new(HeaderBearerAuth)))
        .with_authorizer(Some(Arc::new(DatasetAcl)));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Alice only sees `public` on GET /v1/datasets
    let alice_list: Value = client
        .get(format!("{base}/v1/datasets"))
        .header(header::AUTHORIZATION, "Bearer alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = alice_list["datasets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert_eq!(names, vec!["public"]);

    // Alice cannot GET /v1/datasets/secret or POST /v1/datasets or POST compact
    assert_eq!(
        client
            .get(format!("{base}/v1/datasets/secret"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/datasets"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .json(&json!({"name": "forbidden_ds"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/datasets/public/compact"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Admin can create and delete datasets via HTTP and MCP
    assert_eq!(
        client
            .post(format!("{base}/v1/datasets"))
            .header(header::AUTHORIZATION, "Bearer admin")
            .json(&json!({"name": "admin_ds"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .delete(format!("{base}/v1/datasets/admin_ds"))
            .header(header::AUTHORIZATION, "Bearer admin")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    handle.abort();
}

#[tokio::test]
async fn lo_dataset_shortcut_routes_acl_headers_and_structured_errors() {
    struct LoMockExt;
    impl RenaPlugin for LoMockExt {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: "rena.lo.mock".into(),
                group: "lo".into(),
                version: "v1".into(),
                kind: PluginKind::Extension,
                summary: "Mock LO router test".into(),
                capabilities: vec![],
                dependencies: vec![],
            }
        }
    }
    impl ApiExtensionPlugin for LoMockExt {
        fn resources(&self) -> Vec<ResourceSpec> {
            vec![ResourceSpec {
                name: "refs".into(),
                singular: "ref".into(),
                scope: ResourceScope::Both,
                summary: "Refs".into(),
                subresources: vec![],
                operations: vec![
                    OperationSpec {
                        id: "lo.v1.refs.fork".into(),
                        resource: "refs".into(),
                        http_method: HttpVerb::Post,
                        path_template: "/refs/{ref}:fork".into(),
                        op: ApiOp::Write,
                        summary: "Fork ref".into(),
                        mcp_tool: None,
                    },
                    OperationSpec {
                        id: "lo.v1.refs.precond".into(),
                        resource: "refs".into(),
                        http_method: HttpVerb::Post,
                        path_template: "/refs/canonical:reconcile".into(),
                        op: ApiOp::Write,
                        summary: "Reconcile".into(),
                        mcp_tool: None,
                    },
                    OperationSpec {
                        id: "lo.v1.refs.feed".into(),
                        resource: "refs".into(),
                        http_method: HttpVerb::Get,
                        path_template: "/feed".into(),
                        op: ApiOp::Read,
                        summary: "Feed".into(),
                        mcp_tool: None,
                    },
                ],
            }]
        }

        fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
            match req.operation_id.as_str() {
                "lo.v1.refs.fork" => {
                    if req.headers.get("accept").map(String::as_str) == Some("text/turtle") {
                        return Err(PluginError::NotAcceptable(
                            "only application/json supported".into(),
                        ));
                    }
                    Ok(PluginResponse::ok(json!({
                        "dataset": req.dataset,
                        "ref": req.path_params.get("ref"),
                        "if_match": req.headers.get("if-match"),
                        "request_id": req.headers.get("x-request-id"),
                    })))
                }
                "lo.v1.refs.precond" => {
                    if !req.headers.contains_key("if-match") {
                        return Err(PluginError::Structured {
                            status: 428,
                            code: "PRECONDITION_REQUIRED".into(),
                            message: "If-Match header required".into(),
                            details: json!({ "pointer": "/headers/if-match" }),
                        });
                    }
                    Ok(PluginResponse::ok(json!({ "ok": true })))
                }
                "lo.v1.refs.feed" => Ok(PluginResponse::ok(json!({ "dataset": req.dataset }))),
                _ => Err(PluginError::NotFound("unknown".into())),
            }
        }
    }

    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(LoMockExt)).unwrap();
    let admin = Arc::new(MockDatasetAdmin::with_defaults());
    let state = ApiServerState::try_new(reg)
        .unwrap()
        .with_dataset_admin(Some(admin))
        .with_authenticator(Some(Arc::new(HeaderBearerAuth)))
        .with_authorizer(Some(Arc::new(DatasetAcl)));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Admin can hit `/v1/datasets/public/lo/refs/branch%3Awt-1:fork` and headers are forwarded
    let ok_resp = client
        .post(format!(
            "{base}/v1/datasets/public/lo/refs/branch%3Awt-1:fork"
        ))
        .header(header::AUTHORIZATION, "Bearer admin")
        .header("If-Match", "\"state-gen:7\"")
        .header("X-Request-Id", "req-lo-1")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_body: Value = ok_resp.json().await.unwrap();
    assert_eq!(ok_body["dataset"], "public");
    assert_eq!(ok_body["ref"], "branch:wt-1");
    assert_eq!(ok_body["if_match"], "\"state-gen:7\"");
    assert_eq!(ok_body["request_id"], "req-lo-1");

    // 406 NotAcceptable mapping
    let not_acc = client
        .post(format!("{base}/v1/datasets/public/lo/refs/main:fork"))
        .header(header::AUTHORIZATION, "Bearer admin")
        .header("Accept", "text/turtle")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(not_acc.status(), StatusCode::NOT_ACCEPTABLE);

    // 428 Structured response preserves details
    let precond = client
        .post(format!(
            "{base}/v1/datasets/public/lo/refs/canonical:reconcile"
        ))
        .header(header::AUTHORIZATION, "Bearer admin")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(precond.status(), StatusCode::PRECONDITION_REQUIRED);
    let precond_body: Value = precond.json().await.unwrap();
    assert_eq!(precond_body["error"]["code"], "PRECONDITION_REQUIRED");
    assert_eq!(
        precond_body["error"]["details"]["pointer"],
        "/headers/if-match"
    );

    // ACL enforced on `/v1/datasets/secret/lo/...` before routing
    let denied = client
        .get(format!("{base}/v1/datasets/secret/lo/feed"))
        .header(header::AUTHORIZATION, "Bearer alice")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    handle.abort();
}

#[tokio::test]
async fn universal_single_v1_dataset_shortcut_routes_preferred_version_acl_and_reserved_subpaths() {
    struct MultiGroupMock {
        id: &'static str,
        group: &'static str,
        version: &'static str,
    }
    impl RenaPlugin for MultiGroupMock {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                contract: PLUGIN_CONTRACT_V1.into(),
                id: self.id.into(),
                group: self.group.into(),
                version: self.version.into(),
                kind: PluginKind::Extension,
                summary: "Universal shortcut test plugin".into(),
                capabilities: vec![],
                dependencies: vec![],
            }
        }
    }
    impl ApiExtensionPlugin for MultiGroupMock {
        fn resources(&self) -> Vec<ResourceSpec> {
            match self.group {
                "causal" => vec![
                    ResourceSpec {
                        name: "branches".into(),
                        singular: "branch".into(),
                        scope: ResourceScope::Dataset,
                        summary: "Causal branches".into(),
                        subresources: vec![],
                        operations: vec![
                            OperationSpec {
                                id: format!("causal.{}.branches.list", self.version),
                                resource: "branches".into(),
                                http_method: HttpVerb::Get,
                                path_template: "/branches".into(),
                                op: ApiOp::Read,
                                summary: "List branches".into(),
                                mcp_tool: None,
                            },
                            OperationSpec {
                                id: format!("causal.{}.branches.create", self.version),
                                resource: "branches".into(),
                                http_method: HttpVerb::Post,
                                path_template: "/branches".into(),
                                op: ApiOp::Write,
                                summary: "Create branch".into(),
                                mcp_tool: None,
                            },
                        ],
                    },
                    ResourceSpec {
                        name: "cluster".into(),
                        singular: "cluster".into(),
                        scope: ResourceScope::Global,
                        summary: "Global-only cluster info".into(),
                        subresources: vec![],
                        operations: vec![OperationSpec {
                            id: format!("causal.{}.cluster.probe", self.version),
                            resource: "cluster".into(),
                            http_method: HttpVerb::Post,
                            path_template: "/cluster/probe".into(),
                            op: ApiOp::Read,
                            summary: "Probe".into(),
                            mcp_tool: None,
                        }],
                    },
                ],
                "lo" => vec![ResourceSpec {
                    name: "feed".into(),
                    singular: "feed".into(),
                    scope: ResourceScope::Both,
                    summary: "LO feed".into(),
                    subresources: vec![],
                    operations: vec![OperationSpec {
                        id: format!("lo.{}.feed.get", self.version),
                        resource: "feed".into(),
                        http_method: HttpVerb::Get,
                        path_template: "/feed".into(),
                        op: ApiOp::Read,
                        summary: "Feed".into(),
                        mcp_tool: None,
                    }],
                }],
                "demo" => vec![ResourceSpec {
                    name: "items".into(),
                    singular: "item".into(),
                    scope: ResourceScope::Dataset,
                    summary: "Demo items".into(),
                    subresources: vec![],
                    operations: vec![OperationSpec {
                        id: format!("demo.{}.items.list", self.version),
                        resource: "items".into(),
                        http_method: HttpVerb::Get,
                        path_template: "/items".into(),
                        op: ApiOp::Read,
                        summary: "Items".into(),
                        mcp_tool: None,
                    }],
                }],
                _ => vec![],
            }
        }

        fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
            Ok(PluginResponse::ok(json!({
                "group": self.group,
                "version": self.version,
                "dataset": req.dataset,
                "operation_id": req.operation_id,
            })))
        }
    }

    ensure_no_proxy();
    let build_registry = || {
        let mut reg = PluginRegistry::new();
        for (id, group, version) in [
            ("rena.test.causal.v1", "causal", "v1"),
            ("rena.test.lo.v1", "lo", "v1"),
            ("rena.test.demo.v1", "demo", "v1"),
            ("rena.test.demo.v2", "demo", "v2"),
        ] {
            reg.register_extension(Arc::new(MultiGroupMock { id, group, version }))
                .unwrap();
        }
        reg
    };

    let admin = Arc::new(MockDatasetAdmin::with_defaults());
    let open_state = ApiServerState::try_new(build_registry())
        .unwrap()
        .with_dataset_admin(Some(admin.clone()));
    let (open_base, open_handle) = spawn_gateway(open_state).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. `causal` and `lo` single-v1 shortcuts route cleanly.
    let causal_resp: Value = client
        .post(format!("{open_base}/v1/datasets/public/causal/branches"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(causal_resp["group"], "causal");
    assert_eq!(causal_resp["version"], "v1");
    assert_eq!(causal_resp["dataset"], "public");

    let lo_resp: Value = client
        .get(format!("{open_base}/v1/datasets/public/lo/feed"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lo_resp["group"], "lo");
    assert_eq!(lo_resp["version"], "v1");
    assert_eq!(lo_resp["dataset"], "public");

    // 2. Multi-version `demo`: shortcut resolves to preferred_version (`v2`), explicit `/v1/api/demo/v1/...` stays `v1`.
    let demo_shortcut: Value = client
        .get(format!("{open_base}/v1/datasets/public/demo/items"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo_shortcut["version"], "v2");

    let demo_v1: Value = client
        .get(format!("{open_base}/v1/api/demo/v1/datasets/public/items"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo_v1["version"], "v1");

    // 3. Built-in `compact` / `backup` stay intact; reserved subpaths `/compact/extra` & `/backup/extra` are rejected.
    assert_eq!(
        client
            .post(format!("{open_base}/v1/datasets/public/compact"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{open_base}/v1/datasets/public/backup"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{open_base}/v1/datasets/public/compact/extra"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{open_base}/v1/datasets/public/backup/extra"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // 4. Unknown group, Global-only scope on shortcut, and missing dataset all fail closed with 404 (Global stays callable at /v1/api/...).
    assert_eq!(
        client
            .get(format!("{open_base}/v1/datasets/public/unknown/items"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!(
                "{open_base}/v1/datasets/public/causal/cluster/probe"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{open_base}/v1/api/causal/v1/cluster/probe"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .get(format!("{open_base}/v1/datasets/missing/causal/branches"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    open_handle.abort();

    // 5. Auth + ACL checks on universal shortcuts.
    let auth_state = ApiServerState::try_new(build_registry())
        .unwrap()
        .with_dataset_admin(Some(admin))
        .with_authenticator(Some(Arc::new(HeaderBearerAuth)))
        .with_authorizer(Some(Arc::new(DatasetAcl)));
    let (auth_base, auth_handle) = spawn_gateway(auth_state).await;

    assert_eq!(
        client
            .get(format!("{auth_base}/v1/datasets/public/causal/branches"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .get(format!("{auth_base}/v1/datasets/secret/causal/branches"))
            .header(header::AUTHORIZATION, "Bearer alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(format!("{auth_base}/v1/datasets/public/compact/extra"))
            .header(header::AUTHORIZATION, "Bearer admin")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(format!(
                "{auth_base}/v1/datasets/public/causal/cluster/probe"
            ))
            .header(header::AUTHORIZATION, "Bearer admin")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    auth_handle.abort();
}
