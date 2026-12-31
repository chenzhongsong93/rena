use axum::http::header;
use rena_fuseki::oag_tools_http::{load_oag_tools_bytes, OagToolsMount};
use rena_fuseki::state::AppState;
use rena_storage::DiskDataset;
use reqwest::{Client, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const DS: &str = "depds";

fn ensure_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

async fn spawn_router() -> (String, tokio::task::JoinHandle<()>, tempfile::TempDir) {
    ensure_no_proxy();
    let dir = tempfile::tempdir().expect("tempdir");
    let ds = DiskDataset::open(dir.path(), 1).expect("open disk dataset");
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);

    let tools_doc = r#"PREFIX oag: <https://rena.dev/oag#>
<https://ex.dev/tool/Ping>
    a oag:DataTool ;
    oag:name "ping_legacy" ;
    oag:description "Ping query" ;
    oag:perspectiveSafe true ;
    oag:sparql "SELECT ?s WHERE { ?s ?p ?o }" .
"#;
    let tools = load_oag_tools_bytes(tools_doc.as_bytes(), "deprecation-test").unwrap();
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_oag_tools(Some(Arc::new(OagToolsMount {
            tools: Arc::new(tools),
            action: None,
        })));
    let app = rena_fuseki::routes::router(st);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), handle, dir)
}

fn assert_deprecated_headers(resp: &Response, expected_link: &str, expected_successor_hint: &str) {
    let headers = resp.headers();
    let dep = headers
        .get("deprecation")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(
        dep, "true",
        "missing/invalid Deprecation header: {headers:?}"
    );

    let link = headers
        .get(header::LINK)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(
        link, expected_link,
        "missing/unexpected Link header: {headers:?}"
    );

    let x_dep = headers
        .get("x-rena-deprecated")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        !x_dep.is_empty() && x_dep.contains(expected_successor_hint),
        "missing/unexpected X-Rena-Deprecated header '{x_dep}': {headers:?}"
    );
}

#[tokio::test]
async fn wp_p3_2_legacy_mcp_and_all_six_scenario_routes_emit_deprecation_headers() {
    let (base, server, _dir) = spawn_router().await;
    let client = Client::builder().no_proxy().build().unwrap();

    let expected_mcp_link = "</mcp>; rel=\"successor-version\"";
    let expected_sc_link = format!("</v1/api/lo/v1/datasets/{DS}/refs>; rel=\"successor-version\"");

    // 1. Legacy /dataset/{ds}/mcp POST (success) + error (404 missing ds) + GET + DELETE
    let mcp_init = client
        .post(format!("{base}/dataset/{DS}/mcp"))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "dep-test", "version": "0.1" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_init.status(), StatusCode::OK);
    assert_deprecated_headers(&mcp_init, expected_mcp_link, "/mcp");

    let mcp_get = client
        .get(format!("{base}/dataset/{DS}/mcp"))
        .send()
        .await
        .unwrap();
    assert_deprecated_headers(&mcp_get, expected_mcp_link, "/mcp");

    let mcp_del = client
        .delete(format!("{base}/dataset/{DS}/mcp"))
        .send()
        .await
        .unwrap();
    assert_deprecated_headers(&mcp_del, expected_mcp_link, "/mcp");

    let mcp_missing = client
        .post(format!("{base}/dataset/no_such_ds/mcp"))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_missing.status(), StatusCode::NOT_FOUND);
    assert_deprecated_headers(&mcp_missing, expected_mcp_link, "/mcp");

    // 2. All 6 /dataset/{ds}/scenario* routes (success + error), preserving legacy behavior
    let sc_create = client
        .post(format!("{base}/dataset/{DS}/scenario?name=urn:sc:one"))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_create.status(), StatusCode::CREATED);
    assert_deprecated_headers(&sc_create, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_get = client
        .get(format!("{base}/dataset/{DS}/scenario?name=urn:sc:one"))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_get.status(), StatusCode::OK);
    assert_deprecated_headers(&sc_get, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_list = client
        .get(format!("{base}/dataset/{DS}/scenario/list"))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_list.status(), StatusCode::OK);
    assert_deprecated_headers(&sc_list, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_detail = client
        .get(format!(
            "{base}/dataset/{DS}/scenario/detail?name=urn:sc:one"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_detail.status(), StatusCode::OK);
    assert_deprecated_headers(&sc_detail, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_detail_err = client
        .get(format!(
            "{base}/dataset/{DS}/scenario/detail?name=urn:sc:missing"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_detail_err.status(), StatusCode::NOT_FOUND);
    assert_deprecated_headers(&sc_detail_err, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_preview = client
        .get(format!(
            "{base}/dataset/{DS}/scenario/preview?name=urn:sc:one"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_preview.status(), StatusCode::OK);
    assert_deprecated_headers(&sc_preview, &expected_sc_link, "/v1/api/lo/v1/datasets/");
    let preview_json: Value = sc_preview.json().await.unwrap();

    let sc_patch_err = client
        .post(format!("{base}/dataset/{DS}/scenario/patch"))
        .json(&json!({ "name": "urn:sc:one" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_patch_err.status(), StatusCode::BAD_REQUEST);
    assert_deprecated_headers(&sc_patch_err, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_patch = client
        .post(format!("{base}/dataset/{DS}/scenario/patch"))
        .json(&json!({
            "name": "urn:sc:one",
            "expectedVersion": preview_json["version"],
            "previewDigest": preview_json["previewDigest"],
            "adds": {
                "insert": [{
                    "s": { "type": "uri", "value": "urn:ex:s" },
                    "p": { "type": "uri", "value": "urn:ex:p" },
                    "o": { "type": "uri", "value": "urn:ex:o" }
                }],
                "remove": []
            },
            "deletes": { "insert": [], "remove": [] }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_patch.status(), StatusCode::OK);
    assert_deprecated_headers(&sc_patch, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    let sc_merge = client
        .post(format!("{base}/dataset/{DS}/scenario/merge"))
        .json(&json!({ "name": "urn:sc:one" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_merge.status(), StatusCode::OK);
    assert_deprecated_headers(&sc_merge, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    // DELETE missing returns 404 with deprecation headers as well
    let sc_del_err = client
        .delete(format!("{base}/dataset/{DS}/scenario?name=urn:sc:missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(sc_del_err.status(), StatusCode::NOT_FOUND);
    assert_deprecated_headers(&sc_del_err, &expected_sc_link, "/v1/api/lo/v1/datasets/");

    // 3. Non-deprecated routes must NOT emit Deprecation headers
    let health = client.get(format!("{base}/$/health")).send().await.unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert!(health.headers().get("deprecation").is_none());
    assert!(health.headers().get("x-rena-deprecated").is_none());

    let query = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header(header::CONTENT_TYPE, "application/sparql-query")
        .header(header::ACCEPT, "application/sparql-results+json")
        .body("SELECT * WHERE { ?s ?p ?o } LIMIT 1")
        .send()
        .await
        .unwrap();
    assert_eq!(query.status(), StatusCode::OK);
    assert!(query.headers().get("deprecation").is_none());
    assert!(query.headers().get("x-rena-deprecated").is_none());

    server.abort();
}
