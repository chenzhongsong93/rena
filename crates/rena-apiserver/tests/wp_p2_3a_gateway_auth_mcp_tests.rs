use axum::http::{HeaderMap, StatusCode};
use rena_apiserver::{
    router, ApiAuthenticator, ApiAuthorizer, ApiCallerIdentity, ApiServerState, HEADER_MCP_PROFILE,
    HEADER_ON_BEHALF_OF, WORLD_DATASET_TOOL,
};
use rena_plugin_spi::{
    ApiExtensionPlugin, ApiOp, BackupDatasetRequest, CallerPrincipalKind, CreateDatasetRequest,
    DatasetAdminPort, DatasetOpReceipt, DatasetRecord, HttpVerb, McpProfile, McpToolBinding,
    McpToolSpec, OperationSpec, PluginError, PluginHealth, PluginKind, PluginManifest,
    PluginRegistry, PluginRequest, PluginResponse, PluginResult, RenaPlugin, RequestTransport,
    ResourceScope, ResourceSpec, PLUGIN_CONTRACT_V1,
};
use reqwest::header;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

struct MockDatasetAdmin;

impl DatasetAdminPort for MockDatasetAdmin {
    fn default_dataset(&self) -> &str {
        "default"
    }
    fn exists(&self, name: &str) -> bool {
        name == "default"
    }
    fn list(&self) -> PluginResult<Vec<DatasetRecord>> {
        Ok(vec![DatasetRecord {
            name: "default".into(),
            db_type: "rena-mem".into(),
            union_default_graph: false,
            active_branches: vec!["main".into()],
            created_at: 1,
        }])
    }
    fn get(&self, name: &str) -> PluginResult<DatasetRecord> {
        Ok(DatasetRecord {
            name: name.into(),
            db_type: "rena-mem".into(),
            union_default_graph: false,
            active_branches: vec!["main".into()],
            created_at: 1,
        })
    }
    fn create(&self, req: CreateDatasetRequest) -> PluginResult<DatasetRecord> {
        Ok(DatasetRecord {
            name: req.name,
            db_type: req.db_type.unwrap_or_else(|| "rena-mem".into()),
            union_default_graph: false,
            active_branches: Vec::new(),
            created_at: 1,
        })
    }
    fn delete(&self, dataset: &str) -> PluginResult<DatasetOpReceipt> {
        Ok(DatasetOpReceipt {
            dataset: dataset.into(),
            operation: "delete".into(),
            status: "deleted".into(),
            details: Value::Null,
        })
    }
    fn compact(&self, dataset: &str) -> PluginResult<DatasetOpReceipt> {
        Ok(DatasetOpReceipt {
            dataset: dataset.into(),
            operation: "compact".into(),
            status: "compacted".into(),
            details: Value::Null,
        })
    }
    fn backup(&self, dataset: &str, _req: BackupDatasetRequest) -> PluginResult<DatasetOpReceipt> {
        Ok(DatasetOpReceipt {
            dataset: dataset.into(),
            operation: "backup".into(),
            status: "backed_up".into(),
            details: Value::Null,
        })
    }
}

struct MultiPrincipalAuth;

impl ApiAuthenticator for MultiPrincipalAuth {
    fn authenticate(&self, headers: &HeaderMap) -> Result<ApiCallerIdentity, String> {
        let tok = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or_else(|| "missing bearer".to_string())?;
        Ok(match tok {
            "tok-agent" => ApiCallerIdentity {
                tenant: "t1".into(),
                user: "bot".into(),
                principal_kind: CallerPrincipalKind::AutonomousAgent,
                max_mcp_profile: McpProfile::Agent,
                ..Default::default()
            },
            "tok-author" => ApiCallerIdentity {
                tenant: "t1".into(),
                user: "alice".into(),
                principal_kind: CallerPrincipalKind::HumanAuthor,
                max_mcp_profile: McpProfile::Author,
                ..Default::default()
            },
            "tok-proxy" => ApiCallerIdentity {
                tenant: "t1".into(),
                user: "gateway-svc".into(),
                principal_kind: CallerPrincipalKind::TrustedPlatformProxy,
                max_mcp_profile: McpProfile::Author,
                ..Default::default()
            },
            "tok-admin" => ApiCallerIdentity {
                tenant: "t1".into(),
                user: "root".into(),
                principal_kind: CallerPrincipalKind::SystemAdmin,
                max_mcp_profile: McpProfile::Admin,
                ..Default::default()
            },
            _ => return Err("unknown token".into()),
        })
    }
}

struct AllowAllAuthorizer;

impl ApiAuthorizer for AllowAllAuthorizer {
    fn authorize(&self, _tenant: &str, _user: &str, _scope: &str, _op: ApiOp) -> bool {
        true
    }
}

#[derive(Default)]
struct RecordingCausalStub {
    last_callers: Arc<Mutex<Vec<rena_plugin_spi::PluginCaller>>>,
}

impl RenaPlugin for RecordingCausalStub {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.causal.stub".into(),
            group: "causal".into(),
            version: "v1".into(),
            kind: PluginKind::Extension,
            summary: "Decoupled primitive gateway stub".into(),
            capabilities: vec!["causal".into()],
            dependencies: Vec::new(),
        }
    }
    fn health(&self) -> PluginHealth {
        PluginHealth::ready()
    }
}

fn stub_spec(name: &str, actions: &[&str]) -> McpToolSpec {
    McpToolSpec {
        name: name.into(),
        description: format!("Stub {name}"),
        input_schema: json!({
            "type": "object",
            "properties": { "action": { "type": "string", "enum": actions } }
        }),
    }
}

impl ApiExtensionPlugin for RecordingCausalStub {
    fn resources(&self) -> Vec<ResourceSpec> {
        vec![ResourceSpec {
            name: "branches".into(),
            singular: "branch".into(),
            scope: ResourceScope::Both,
            summary: "Stub branches".into(),
            subresources: Vec::new(),
            operations: vec![
                OperationSpec {
                    id: "causal.v1.branches.list".into(),
                    resource: "branches".into(),
                    http_method: HttpVerb::Get,
                    path_template: "/branches".into(),
                    op: ApiOp::Read,
                    summary: "list".into(),
                    mcp_tool: None,
                },
                OperationSpec {
                    id: "causal.v1.branches.mutate".into(),
                    resource: "branches".into(),
                    http_method: HttpVerb::Post,
                    path_template: "/branches/{branch}/mutate".into(),
                    op: ApiOp::Write,
                    summary: "mutate".into(),
                    mcp_tool: None,
                },
                OperationSpec {
                    id: "causal.v1.branches.budget_fail".into(),
                    resource: "branches".into(),
                    http_method: HttpVerb::Post,
                    path_template: "/branches/{branch}/budget_fail".into(),
                    op: ApiOp::Write,
                    summary: "trigger 422".into(),
                    mcp_tool: None,
                },
            ],
        }]
    }

    fn mcp_tools(&self) -> Vec<McpToolBinding> {
        let mut ctx_prof = BTreeMap::new();
        ctx_prof.insert("sparql".into(), McpProfile::Author);
        ctx_prof.insert("get".into(), McpProfile::Author);
        let mut commit_prof = BTreeMap::new();
        commit_prof.insert("mutate".into(), McpProfile::Author);
        commit_prof.insert("proposal_approve".into(), McpProfile::Admin);
        let mut tl_prof = BTreeMap::new();
        tl_prof.insert("delete".into(), McpProfile::Author);

        vec![
            McpToolBinding {
                operation_id: "causal.v1.mcp.world_context".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Read,
                action_ops: BTreeMap::from([
                    ("context".into(), ApiOp::Read),
                    ("sparql".into(), ApiOp::Read),
                    ("get".into(), ApiOp::Read),
                ]),
                min_profile: McpProfile::Agent,
                action_min_profiles: ctx_prof,
                default_action: Some("context".into()),
                spec: stub_spec("world_context", &["context", "sparql", "get"]),
                agent_spec: Some(stub_spec("world_context", &["context"])),
            },
            McpToolBinding {
                operation_id: "causal.v1.mcp.world_stage".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Write,
                action_ops: BTreeMap::from([("stage".into(), ApiOp::Write)]),
                min_profile: McpProfile::Agent,
                action_min_profiles: BTreeMap::new(),
                default_action: Some("stage".into()),
                spec: stub_spec("world_stage", &["stage"]),
                agent_spec: None,
            },
            McpToolBinding {
                operation_id: "causal.v1.mcp.world_rehearse".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Read,
                action_ops: BTreeMap::from([("rehearse".into(), ApiOp::Read)]),
                min_profile: McpProfile::Agent,
                action_min_profiles: BTreeMap::new(),
                default_action: Some("rehearse".into()),
                spec: stub_spec("world_rehearse", &["rehearse"]),
                agent_spec: None,
            },
            McpToolBinding {
                operation_id: "causal.v1.mcp.world_commit".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Write,
                action_ops: BTreeMap::from([
                    ("step".into(), ApiOp::Write),
                    ("mutate".into(), ApiOp::Write),
                    ("proposal_approve".into(), ApiOp::Admin),
                ]),
                min_profile: McpProfile::Agent,
                action_min_profiles: commit_prof,
                default_action: Some("step".into()),
                spec: stub_spec("world_commit", &["step", "mutate", "proposal_approve"]),
                agent_spec: Some(stub_spec("world_commit", &["step"])),
            },
            McpToolBinding {
                operation_id: "causal.v1.mcp.world_plan".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Read,
                action_ops: BTreeMap::from([("plan".into(), ApiOp::Read)]),
                min_profile: McpProfile::Agent,
                action_min_profiles: BTreeMap::new(),
                default_action: Some("plan".into()),
                spec: stub_spec("world_plan", &["plan"]),
                agent_spec: None,
            },
            McpToolBinding {
                operation_id: "causal.v1.mcp.world_timeline".into(),
                resource: "branches".into(),
                scope: ResourceScope::Both,
                default_op: ApiOp::Write,
                action_ops: BTreeMap::from([
                    ("list".into(), ApiOp::Read),
                    ("delete".into(), ApiOp::Write),
                ]),
                min_profile: McpProfile::Agent,
                action_min_profiles: tl_prof,
                default_action: Some("list".into()),
                spec: stub_spec("world_timeline", &["list", "delete"]),
                agent_spec: Some(stub_spec("world_timeline", &["list"])),
            },
        ]
    }

    fn handle(&self, req: PluginRequest) -> PluginResult<PluginResponse> {
        if req.operation_id == "causal.v1.branches.budget_fail" {
            return Err(PluginError::UnprocessableEntity(
                "FOCUS_BUDGET_EXCEEDED: orphan stock rejected".into(),
            ));
        }
        self.last_callers.lock().unwrap().push(req.caller.clone());
        Ok(PluginResponse::ok(json!({
            "operation_id": req.operation_id,
            "transport": if req.transport == RequestTransport::Mcp { "mcp" } else { "http" },
            "on_behalf_of": req.caller.on_behalf_of,
            "effective_profile": req.caller.effective_mcp_profile.as_str(),
            "principal_kind": req.caller.principal_kind.as_str(),
        })))
    }
}

fn parse_mcp_body(txt: &str) -> Value {
    let trimmed = txt.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).expect("json rpc body");
    }
    for line in trimmed.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            let candidate = rest.trim();
            if !candidate.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                    return v;
                }
            }
        }
    }
    panic!("unexpected MCP response payload: {txt}");
}

async fn mcp_session_rpc(
    client: &reqwest::Client,
    url: &str,
    bearer: &str,
    profile_hdr: Option<&str>,
    obo_hdr: Option<&str>,
    method: &str,
    params: Value,
) -> (Value, Map<String, Value>) {
    let mut init_req = client
        .post(url)
        .bearer_auth(bearer)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "wp-p2-3a-test", "version": "0.1" }
            }
        }));
    if let Some(p) = profile_hdr {
        init_req = init_req.header(HEADER_MCP_PROFILE, p);
    }
    let init_resp = init_req.send().await.unwrap();
    assert_eq!(init_resp.status(), StatusCode::OK);
    let sid = init_resp
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    client
        .post(url)
        .bearer_auth(bearer)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();

    let mut rpc_req = client
        .post(url)
        .bearer_auth(bearer)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }));
    if let Some(p) = profile_hdr {
        rpc_req = rpc_req.header(HEADER_MCP_PROFILE, p);
    }
    if let Some(o) = obo_hdr {
        rpc_req = rpc_req.header(HEADER_ON_BEHALF_OF, o);
    }
    let resp = rpc_req.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = parse_mcp_body(&resp.text().await.unwrap());
    let obj = v["result"].as_object().cloned().unwrap_or_default();
    (v, obj)
}

#[tokio::test]
async fn dual_gate_mcp_clamping_on_behalf_of_guard_and_422_focus_status() {
    let callers = Arc::new(Mutex::new(Vec::new()));
    let mut reg = PluginRegistry::new();
    reg.register_extension(Arc::new(RecordingCausalStub {
        last_callers: Arc::clone(&callers),
    }))
    .unwrap();
    let state = ApiServerState::try_new(reg)
        .unwrap()
        .with_dataset_admin(Some(Arc::new(MockDatasetAdmin)))
        .with_authenticator(Some(Arc::new(MultiPrincipalAuth)))
        .with_authorizer(Some(Arc::new(AllowAllAuthorizer)));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. Agent lists 6 tools even when trying to escalate via X-Rena-Mcp-Profile: admin OR ?profile=admin!
    for (url, prof_hdr) in [
        (format!("{base}/mcp"), Some("admin")),
        (format!("{base}/mcp?profile=admin"), None),
    ] {
        let (_, res) = mcp_session_rpc(
            &client,
            &url,
            "tok-agent",
            prof_hdr,
            None,
            "tools/list",
            json!({}),
        )
        .await;
        let tools = res["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6, "agent must stay clamped to 6 tools ({url})");
        assert!(!tools.iter().any(|t| t["name"] == WORLD_DATASET_TOOL));
        let wc = tools.iter().find(|t| t["name"] == "world_context").unwrap();
        assert_eq!(
            wc["inputSchema"]["properties"]["action"]["enum"],
            json!(["context"])
        );
        let wcommit = tools.iter().find(|t| t["name"] == "world_commit").unwrap();
        assert_eq!(
            wcommit["inputSchema"]["properties"]["action"]["enum"],
            json!(["step"])
        );
    }

    // 2. Agent direct tools/call on `world_dataset` OR `world_context(sparql)` OR `world_commit(mutate)` -> 403 FORBIDDEN even with ?profile=admin!
    for (tool, args) in [
        (WORLD_DATASET_TOOL, json!({ "action": "list" })),
        ("world_context", json!({ "action": "sparql" })),
        ("world_commit", json!({ "action": "mutate" })),
        ("world_timeline", json!({ "action": "delete" })),
    ] {
        let (_, res) = mcp_session_rpc(
            &client,
            &format!("{base}/mcp?profile=admin"),
            "tok-agent",
            Some("admin"),
            None,
            "tools/call",
            json!({ "name": tool, "arguments": args }),
        )
        .await;
        assert_eq!(res["isError"], true, "tool {tool} should be 403 for agent");
        assert_eq!(res["structuredContent"]["error"]["code"], "FORBIDDEN");
    }

    // 3. Author sees 7 tools, cannot escalate to admin (`proposal_approve` 403), and can downgrade to 6 tools via `?profile=agent`.
    let (_, author_7) = mcp_session_rpc(
        &client,
        &format!("{base}/mcp"),
        "tok-author",
        Some("admin"),
        None,
        "tools/list",
        json!({}),
    )
    .await;
    assert_eq!(author_7["tools"].as_array().unwrap().len(), 7);
    let (_, author_6) = mcp_session_rpc(
        &client,
        &format!("{base}/mcp?profile=agent"),
        "tok-author",
        None,
        None,
        "tools/list",
        json!({}),
    )
    .await;
    assert_eq!(author_6["tools"].as_array().unwrap().len(), 6);
    let (_, denied_admin_action) = mcp_session_rpc(
        &client,
        &format!("{base}/mcp"),
        "tok-author",
        Some("admin"),
        None,
        "tools/call",
        json!({ "name": "world_commit", "arguments": { "action": "proposal_approve" } }),
    )
    .await;
    assert_eq!(denied_admin_action["isError"], true);
    assert_eq!(
        denied_admin_action["structuredContent"]["error"]["code"],
        "FORBIDDEN"
    );

    // 4. `on_behalf_of` impersonation blocked 403 for Agent/Author/Admin on HTTP & MCP, allowed ONLY for TrustedPlatformProxy; mismatch -> 400.
    for tok in ["tok-agent", "tok-author", "tok-admin"] {
        let http_deny = client
            .post(format!("{base}/v1/api/causal/v1/branches/main/mutate"))
            .bearer_auth(tok)
            .header(HEADER_ON_BEHALF_OF, "victim-user")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(http_deny.status(), StatusCode::FORBIDDEN, "tok={tok}");

        let (_, mcp_deny) = mcp_session_rpc(
            &client,
            &format!("{base}/mcp"),
            tok,
            None,
            Some("victim-user"),
            "tools/call",
            json!({ "name": "world_commit", "arguments": { "action": "step" } }),
        )
        .await;
        assert_eq!(mcp_deny["isError"], true);
        assert_eq!(mcp_deny["structuredContent"]["error"]["code"], "FORBIDDEN");
    }

    let mismatch = client
        .post(format!("{base}/v1/api/causal/v1/branches/main/mutate"))
        .bearer_auth("tok-proxy")
        .header(HEADER_ON_BEHALF_OF, "editor-a")
        .json(&json!({ "on_behalf_of": "editor-b" }))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);

    let proxy_ok = client
        .post(format!("{base}/v1/api/causal/v1/branches/main/mutate"))
        .bearer_auth("tok-proxy")
        .header(HEADER_ON_BEHALF_OF, "editor-a")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(proxy_ok.status(), StatusCode::OK);
    let proxy_json: Value = proxy_ok.json().await.unwrap();
    assert_eq!(proxy_json["on_behalf_of"], "editor-a");
    assert_eq!(proxy_json["principal_kind"], "trusted_platform_proxy");

    // 5. `PluginError::UnprocessableEntity` -> HTTP 422 FOCUS_BUDGET_EXCEEDED
    let budget_resp = client
        .post(format!("{base}/v1/api/causal/v1/branches/main/budget_fail"))
        .bearer_auth("tok-agent")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(budget_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let budget_json: Value = budget_resp.json().await.unwrap();
    assert_eq!(budget_json["error"]["code"], "FOCUS_BUDGET_EXCEEDED");

    handle.abort();
}
