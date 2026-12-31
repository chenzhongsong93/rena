mod common;

use axum::http::{header, HeaderMap, StatusCode};
use common::spawn;
use rena_fuseki::auth::{AclPolicy, AuthMcpProfile, AuthPolicy, AuthPrincipalKind, Op};
use rena_fuseki::oag_tools_http::{load_oag_tools_bytes, OagToolsMount};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use rmcp::model::CallToolRequestParams;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const TOOLS_MIXED: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/SafeLookup>
    a oag:DataTool ;
    oag:name "safe_lookup" ;
    oag:description "Explicitly perspective safe tool" ;
    oag:perspectiveSafe true ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .

<https://ex.dev/tool/UnsafeLookup>
    a oag:DataTool ;
    oag:name "unsafe_lookup" ;
    oag:description "Default unsafe tool without oag:perspectiveSafe" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .
"#;

const TOOLS_UNSAFE_ONLY: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/UnsafeOnly>
    a oag:DataTool ;
    oag:name "unsafe_only" ;
    oag:description "Legacy unrestricted query" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .
"#;

struct HeaderPrincipalAuth;

impl AuthPolicy for HeaderPrincipalAuth {
    fn verify(&self, headers: &HeaderMap) -> Result<(), String> {
        self.authenticate(headers).map(|_| ())
    }

    fn authenticate(&self, headers: &HeaderMap) -> Result<rena_fuseki::auth::VerifiedUser, String> {
        let user = headers
            .get("x-test-user")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "missing x-test-user".to_string())?;
        Ok(rena_fuseki::auth::VerifiedUser {
            tenant: "default".into(),
            user: user.into(),
        })
    }

    fn caller_profile(&self, _tenant: &str, user: &str) -> (AuthPrincipalKind, AuthMcpProfile) {
        match user {
            "author" => (AuthPrincipalKind::HumanAuthor, AuthMcpProfile::Author),
            "admin" => (AuthPrincipalKind::SystemAdmin, AuthMcpProfile::Admin),
            _ => (AuthPrincipalKind::AutonomousAgent, AuthMcpProfile::Agent),
        }
    }
}

struct AllowReadAllAcl;

impl AclPolicy for AllowReadAllAcl {
    fn authorize(&self, _tenant: &str, _user: &str, _dataset: &str, op: Op) -> bool {
        op == Op::Read || op == Op::Write || op == Op::Admin
    }
}

fn seed_dataset(ds: &MemoryDataset, with_live_branch: bool) {
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("urn:ex:n1")),
        NamedNode::new("https://ex.dev/ns/label"),
        Term::Literal(Literal {
            lexical: "alpha".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    ))
    .unwrap();
    if with_live_branch {
        tx.insert(&Quad {
            g: Some(NamedNode::new("urn:rena:world:demo:branch:main:meta")),
            s: Term::NamedNode(NamedNode::new("urn:rena:world:demo:branch:main:meta")),
            p: NamedNode::new("urn:rena:world-vocab:head"),
            o: Term::Literal(Literal {
                lexical: "v2:demo".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
    }
    tx.commit().unwrap();
}

fn build_guard_app(tools_doc: &str, with_auth: bool, with_live_branch: bool) -> axum::Router {
    let ds = MemoryDataset::new(1);
    seed_dataset(&ds, with_live_branch);
    let mut datasets = HashMap::new();
    datasets.insert("demo".into(), ds);
    let auth: Option<Arc<dyn AuthPolicy>> = with_auth.then(|| Arc::new(HeaderPrincipalAuth) as _);
    let acl: Option<Arc<dyn AclPolicy>> = with_auth.then(|| Arc::new(AllowReadAllAcl) as _);
    let reg = load_oag_tools_bytes(tools_doc.as_bytes(), "guard-tools").unwrap();
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        auth,
    )
    .with_acl(acl)
    .with_oag_tools(Some(Arc::new(OagToolsMount {
        tools: Arc::new(reg),
        action: None,
    })));
    rena_fuseki::routes::router(st)
}

fn parse_mcp_payload(text: &str) -> Value {
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).expect("valid json rpc");
    }
    for line in trimmed.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            let trimmed_data = rest.trim();
            if !trimmed_data.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(trimmed_data) {
                    return v;
                }
            }
        }
    }
    panic!("unexpected MCP response payload: {text}");
}

async fn mcp_open_session(client: &reqwest::Client, url: &str, user: &str) -> (u16, String, Value) {
    let resp = client
        .post(url)
        .header("x-test-user", user)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "oag-guard-test", "version": "0.1" }
            }
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.text().await.unwrap();
    if status != 200 {
        let parsed = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => Value::String(body),
        };
        return (status, sid, parsed);
    }
    let ack = client
        .post(url)
        .header("x-test-user", user)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();
    assert!(ack.status().is_success());
    (status, sid, parse_mcp_payload(&body))
}

async fn mcp_session_call(
    client: &reqwest::Client,
    url: &str,
    user: &str,
    sid: &str,
    method: &str,
    params: Value,
) -> (u16, Value) {
    let resp = client
        .post(url)
        .header("x-test-user", user)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", sid)
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let v = if status == 200 {
        parse_mcp_payload(&text)
    } else {
        match serde_json::from_str(&text) {
            Ok(val) => val,
            Err(_) => Value::String(text),
        }
    };
    (status, v)
}

#[tokio::test]
async fn unauthenticated_static_oag_and_mcp_compat_paths_have_zero_regression() {
    let app = build_guard_app(TOOLS_UNSAFE_ONLY, false, false);
    let base = spawn(app).await;
    let mcp_url = format!("{base}/dataset/demo/mcp");

    let client = rmcp::model::ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_uri(mcp_url))
        .await
        .unwrap();
    let listed = client.list_tools(None).await.unwrap();
    assert_eq!(listed.tools.len(), 1);
    assert_eq!(listed.tools[0].name, "unsafe_only");

    let mut args = serde_json::Map::new();
    args.insert("label".into(), Value::String("alpha".into()));
    let called = client
        .call_tool(CallToolRequestParams::new("unsafe_only").with_arguments(args))
        .await
        .unwrap();
    assert_ne!(called.is_error, Some(true));
    let _ = client.cancel().await;

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let list_res = http
        .get(format!("{base}/dataset/demo/oag/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let body: Value = list_res.json().await.unwrap();
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn static_dataset_enforces_perspective_safe_on_autonomous_agent_dual_gates() {
    let app = build_guard_app(TOOLS_MIXED, true, false);
    let base = spawn(app).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mcp_url = format!("{base}/dataset/demo/mcp");

    // 1. AutonomousAgent sees ONLY safe_lookup; unsafe_lookup rejected 403/FORBIDDEN in both MCP & HTTP.
    let (st_init, agent_sid, _) = mcp_open_session(&client, &mcp_url, "agent").await;
    assert_eq!(st_init, 200);
    let (st_list, list_json) = mcp_session_call(
        &client,
        &mcp_url,
        "agent",
        &agent_sid,
        "tools/list",
        json!({}),
    )
    .await;
    assert_eq!(st_list, 200);
    let agent_tools: Vec<&str> = list_json["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(agent_tools, vec!["safe_lookup"]);

    let (_, bad_call) = mcp_session_call(
        &client,
        &mcp_url,
        "agent",
        &agent_sid,
        "tools/call",
        json!({ "name": "unsafe_lookup", "arguments": { "label": "alpha" } }),
    )
    .await;
    assert_eq!(bad_call["error"]["code"], -32003);
    assert!(bad_call["error"]["message"]
        .as_str()
        .unwrap()
        .contains("FORBIDDEN"));

    let (_, ok_call) = mcp_session_call(
        &client,
        &mcp_url,
        "agent",
        &agent_sid,
        "tools/call",
        json!({ "name": "safe_lookup", "arguments": { "label": "alpha" } }),
    )
    .await;
    assert!(ok_call.get("error").is_none());
    assert_ne!(ok_call["result"]["isError"], true);

    let oag_list_agent = client
        .get(format!("{base}/dataset/demo/oag/tools"))
        .header("x-test-user", "agent")
        .send()
        .await
        .unwrap();
    assert_eq!(oag_list_agent.status(), StatusCode::OK);
    let list_body: Value = oag_list_agent.json().await.unwrap();
    assert_eq!(list_body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(list_body["tools"][0]["name"], "safe_lookup");

    let oag_unsafe_agent = client
        .post(format!("{base}/dataset/demo/oag/tools/unsafe_lookup"))
        .header("x-test-user", "agent")
        .json(&json!({ "params": { "label": "alpha" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(oag_unsafe_agent.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        oag_unsafe_agent.json::<Value>().await.unwrap()["error"],
        "FORBIDDEN"
    );

    let oag_safe_agent = client
        .post(format!("{base}/dataset/demo/oag/tools/safe_lookup"))
        .header("x-test-user", "agent")
        .json(&json!({ "params": { "label": "alpha" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(oag_safe_agent.status(), StatusCode::OK);

    // 2. HumanAuthor and SystemAdmin retain full access without regression.
    for role in ["author", "admin"] {
        let (_, sid, _) = mcp_open_session(&client, &mcp_url, role).await;
        let (_, lj) =
            mcp_session_call(&client, &mcp_url, role, &sid, "tools/list", json!({})).await;
        assert_eq!(lj["result"]["tools"].as_array().unwrap().len(), 2);
        let (_, cj) = mcp_session_call(
            &client,
            &mcp_url,
            role,
            &sid,
            "tools/call",
            json!({ "name": "unsafe_lookup", "arguments": { "label": "alpha" } }),
        )
        .await;
        assert!(cj.get("error").is_none());
    }

    // 3. Unsafe-only registry rejects AutonomousAgent even on list_tools & /oag/tools list.
    let unsafe_app = build_guard_app(TOOLS_UNSAFE_ONLY, true, false);
    let ubase = spawn(unsafe_app).await;
    let umcp = format!("{ubase}/dataset/demo/mcp");
    let (st_u, usid, _) = mcp_open_session(&client, &umcp, "agent").await;
    assert_eq!(st_u, 200);
    let (_, ulist) =
        mcp_session_call(&client, &umcp, "agent", &usid, "tools/list", json!({})).await;
    assert_eq!(ulist["error"]["code"], -32003);
    assert!(ulist["error"]["message"]
        .as_str()
        .unwrap()
        .contains("FORBIDDEN"));
    let uhttp_list = client
        .get(format!("{ubase}/dataset/demo/oag/tools"))
        .header("x-test-user", "agent")
        .send()
        .await
        .unwrap();
    assert_eq!(uhttp_list.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn live_branch_dataset_blocks_autonomous_agent_even_with_perspective_safe_tool() {
    let app = build_guard_app(TOOLS_MIXED, true, true);
    let base = spawn(app).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mcp_url = format!("{base}/dataset/demo/mcp");

    // 1. Live branch dataset blocks AutonomousAgent at HTTP /mcp, /oag/tools, and /oag/tools/safe_lookup (even perspectiveSafe true!).
    let (st, _, body) = mcp_open_session(&client, &mcp_url, "agent").await;
    assert_eq!(st, 403, "expected HTTP 403 on live branch /mcp, got {body}");
    assert_eq!(body["error"], "FORBIDDEN");

    let list_resp = client
        .get(format!("{base}/dataset/demo/oag/tools"))
        .header("x-test-user", "agent")
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::FORBIDDEN);

    let call_safe_resp = client
        .post(format!("{base}/dataset/demo/oag/tools/safe_lookup"))
        .header("x-test-user", "agent")
        .json(&json!({ "params": { "label": "alpha" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(call_safe_resp.status(), StatusCode::FORBIDDEN);

    // 2. HumanAuthor & SystemAdmin still succeed on live branch dataset.
    for role in ["author", "admin"] {
        let (ok_st, sid, _) = mcp_open_session(&client, &mcp_url, role).await;
        assert_eq!(ok_st, 200);
        let (_, lj) =
            mcp_session_call(&client, &mcp_url, role, &sid, "tools/list", json!({})).await;
        assert_eq!(lj["result"]["tools"].as_array().unwrap().len(), 2);
        let (_, cj) = mcp_session_call(
            &client,
            &mcp_url,
            role,
            &sid,
            "tools/call",
            json!({ "name": "unsafe_lookup", "arguments": { "label": "alpha" } }),
        )
        .await;
        assert!(cj.get("error").is_none());
    }
}
