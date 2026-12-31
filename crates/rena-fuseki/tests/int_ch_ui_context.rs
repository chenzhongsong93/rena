//! CH-020/024/026/030: authenticated console and tenant-scoped capability discovery.
use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser};
use rena_fuseki::state::AppState;
use rena_storage::MemoryDataset;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tower::ServiceExt;

struct Auth;
impl AuthPolicy for Auth {
    fn verify(&self, headers: &HeaderMap) -> Result<(), String> {
        self.authenticate(headers).map(|_| ())
    }
    fn authenticate(&self, headers: &HeaderMap) -> Result<VerifiedUser, String> {
        let user = headers
            .get("x-user")
            .and_then(|x| x.to_str().ok())
            .ok_or("identity required")?;
        Ok(VerifiedUser {
            tenant: headers
                .get("x-tenant")
                .and_then(|x| x.to_str().ok())
                .unwrap_or("t1")
                .into(),
            user: user.into(),
        })
    }
}
struct Acl;
impl AclPolicy for Acl {
    fn authorize(&self, tenant: &str, user: &str, dataset: &str, op: Op) -> bool {
        tenant == "t1"
            && (user == "admin"
                || (dataset == "alpha" && (op == Op::Read || user == "writer" && op == Op::Write)))
    }
}
fn app() -> axum::Router {
    let datasets = HashMap::from([
        ("alpha".into(), MemoryDataset::new(1)),
        ("private".into(), MemoryDataset::new(1)),
    ]);
    rena_fuseki::routes::router(
        AppState::with_admin(
            datasets,
            vec![],
            HashSet::new(),
            None,
            false,
            Some(Arc::new(Auth)),
        )
        .with_acl(Some(Arc::new(Acl))),
    )
}
async fn call(path: &str, user: Option<&str>, tenant: &str) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri(path).header("x-tenant", tenant);
    if let Some(user) = user {
        builder = builder.header("x-user", user);
    }
    let response = app()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn int_ch_ui001_authenticated_reader_can_open_static_console_only() {
    // 覆盖CH-024: Static assets carry no data; service management remains Admin.
    assert_eq!(call("/ui", None, "t1").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call("/ui", Some("reader"), "t1").await.0, StatusCode::OK);
    assert_eq!(
        call("/ui/assets/app.js", Some("reader"), "t1").await.0,
        StatusCode::OK
    );
    assert_eq!(
        call("/$/server", Some("reader"), "t1").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call("/$/datasets", Some("reader"), "t1").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call("/ui/not-a-resource", Some("reader"), "t1").await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn int_ch_ui002_context_is_filtered_and_permissions_are_real() {
    // 覆盖CH-024: no private dataset names in a reader or foreign tenant response.
    let (status, reader) = call("/$/ui/context", Some("reader"), "t1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reader["globalAdmin"], false);
    assert_eq!(reader["identity"]["user"], "reader");
    assert_eq!(reader["datasets"].as_array().unwrap().len(), 1);
    assert_eq!(reader["datasets"][0]["name"], "alpha");
    assert_eq!(reader["datasets"][0]["canWrite"], false);
    let (_, writer) = call("/$/ui/context", Some("writer"), "t1").await;
    assert_eq!(writer["datasets"][0]["canWrite"], true);
    assert_eq!(writer["datasets"][0]["canAdmin"], false);
    let (_, foreign) = call("/$/ui/context", Some("admin"), "t2").await;
    assert_eq!(foreign["datasets"].as_array().unwrap().len(), 0);
    assert_eq!(foreign["globalAdmin"], false);
    let (_, admin) = call("/$/ui/context", Some("admin"), "t1").await;
    assert_eq!(admin["datasets"].as_array().unwrap().len(), 2);
    assert_eq!(admin["globalAdmin"], true);
}

#[tokio::test]
async fn int_ch_ui003_security_headers_and_method_boundary() {
    // 覆盖CH-026/030: no frame embedding or wildcard context methods.
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/ui")
                .header("x-user", "reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.headers().get("x-frame-options").unwrap(), "DENY");
    let csp = response
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("unsafe-eval"));
    let response = app()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/$/ui/context")
                .header("x-user", "reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn int_ch_ui004_new_operations_are_exact_and_same_origin() {
    // CH-024/030: reject cross-origin writes before any scenario mutation, and reject retired /sd/*.
    let response = app()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/dataset/alpha/scenario/patch")
                .header("x-user", "writer")
                .header("host", "ops.test")
                .header("origin", "https://foreign.test")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/dataset/alpha/scenario/patch")
                .header("x-user", "reader")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        call("/dataset/alpha/scenario/list", Some("reader"), "t1")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call("/dataset/private/scenario/list", Some("reader"), "t1")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call("/dataset/alpha/sd/capabilities", Some("reader"), "t1")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn int_ch_ui005_modules_and_context_do_not_leak_or_cache_identity() {
    // CH-021/024: active workbench & shared context modules are readable; retired SD assets 404.
    for path in [
        "workbench.css",
        "js/panel-workbench.js",
        "js/workbench-api.js",
        "js/workbench-inbox.js",
        "js/workbench-canvas.js",
        "js/request-context.js",
    ] {
        assert_eq!(
            call(&format!("/ui/assets/{path}"), Some("reader"), "t1")
                .await
                .0,
            StatusCode::OK
        );
    }
    for retired in ["sd.css", "js/panel-sd.js", "js/sd-api.js"] {
        assert_eq!(
            call(&format!("/ui/assets/{retired}"), Some("reader"), "t1")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/$/ui/context")
                .header("x-user", "reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(response.headers().get("vary").unwrap(), "Authorization");
}
