//! 批 CG ACL：scenario 路由精确分类与 HTTP 中间件隔离。
//!
//! 覆盖：§3.1.11 CF-SD-005/006；L2 InProc integration（Router + DiskDataset +
//! tower oneshot）。业务请求体刻意使用空输入，使断言聚焦 ACL 层而非 scenario
//! 生命周期；允许请求只需证明没有被 ACL 403 拒绝。

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser};
use rena_fuseki::build_router_full_with_acl;
use rena_storage::DiskDataset;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tower::ServiceExt;

struct HeaderAuth;

impl AuthPolicy for HeaderAuth {
    fn verify(&self, headers: &axum::http::HeaderMap) -> Result<(), String> {
        self.authenticate(headers).map(|_| ())
    }

    fn authenticate(&self, headers: &axum::http::HeaderMap) -> Result<VerifiedUser, String> {
        let user = headers
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "missing x-user".to_string())?;
        let tenant = headers
            .get("x-tenant")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("tenant-a");
        Ok(VerifiedUser {
            tenant: tenant.to_string(),
            user: user.to_string(),
        })
    }
}

struct ScenarioAcl;

impl AclPolicy for ScenarioAcl {
    fn authorize(&self, tenant: &str, user: &str, dataset: &str, op: Op) -> bool {
        tenant == "tenant-a"
            && dataset == "sd-a"
            && match user {
                "reader" => op == Op::Read,
                "writer" => matches!(op, Op::Read | Op::Write),
                _ => false,
            }
    }
}

fn app(dir: &std::path::Path) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("sd-a".to_string(), DiskDataset::open(dir, 1).unwrap());
    build_router_full_with_acl(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        Some(Arc::new(HeaderAuth)),
        None,
        Some(Arc::new(ScenarioAcl)),
    )
}

async fn call(
    app: &axum::Router,
    method: Method,
    path: &str,
    user: Option<&str>,
    tenant: Option<&str>,
) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(user) = user {
        req = req.header("x-user", user);
    }
    if let Some(tenant) = tenant {
        req = req.header("x-tenant", tenant);
    }
    call_request(app, req.body(Body::empty()).unwrap()).await
}

async fn call_body(
    app: &axum::Router,
    method: Method,
    path: &str,
    user: Option<&str>,
    tenant: Option<&str>,
    body: &'static str,
) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(user) = user {
        req = req.header("x-user", user);
    }
    if let Some(tenant) = tenant {
        req = req.header("x-tenant", tenant);
    }
    req = req.header("content-type", "application/json");
    call_request(app, req.body(Body::from(body)).unwrap()).await
}

async fn call_request(app: &axum::Router, req: Request<Body>) -> StatusCode {
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn scenario_acl_reader_writer_and_fail_closed_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());

    // Reader may reach the GET scenario route but cannot reach any write route.
    assert_ne!(
        call(
            &app,
            Method::GET,
            "/dataset/sd-a/scenario",
            Some("reader"),
            None,
        )
        .await,
        StatusCode::FORBIDDEN
    );
    for (method, path) in [
        (Method::POST, "/dataset/sd-a/scenario"),
        (Method::DELETE, "/dataset/sd-a/scenario"),
        (Method::POST, "/dataset/sd-a/scenario/merge"),
    ] {
        assert_eq!(
            call(&app, method.clone(), path, Some("reader"), None).await,
            StatusCode::FORBIDDEN,
            "reader must not write {method} {path}"
        );
    }

    // Writer reaches all three write classifications (handler validation may
    // reject the deliberately empty request, but ACL must not return 403).
    for (method, path) in [
        (Method::POST, "/dataset/sd-a/scenario"),
        (Method::DELETE, "/dataset/sd-a/scenario"),
        (Method::POST, "/dataset/sd-a/scenario/merge"),
    ] {
        assert_ne!(
            call(&app, method.clone(), path, Some("writer"), None).await,
            StatusCode::FORBIDDEN,
            "writer must reach {method} {path}"
        );
    }

    // 合法生命周期：writer 创建空 scenario，reader 读取同一 scenario，
    // writer 合并空分支并删除。这里断言业务成功码，确保 ACL 测试不会以
    // 「任意非 403」掩盖合法三写未真正贯通的问题。
    let scenario = "urn:cg:acl-lifecycle";
    assert_eq!(
        call(
            &app,
            Method::POST,
            &format!("/dataset/sd-a/scenario?name={scenario}"),
            Some("writer"),
            None,
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            &format!("/dataset/sd-a/scenario?name={scenario}"),
            Some("reader"),
            None,
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        call_body(
            &app,
            Method::POST,
            "/dataset/sd-a/scenario/merge",
            Some("writer"),
            None,
            r#"{"name":"urn:cg:acl-lifecycle"}"#,
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            Method::DELETE,
            &format!("/dataset/sd-a/scenario?name={scenario}"),
            Some("writer"),
            None,
        )
        .await,
        StatusCode::OK
    );

    // Authentication, tenant, dataset, and unknown subpath are independent
    // fail-closed boundaries.
    assert_eq!(
        call(&app, Method::GET, "/dataset/sd-a/scenario", None, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/dataset/sd-a/scenario",
            Some("reader"),
            Some("tenant-b"),
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/dataset/sd-b/scenario",
            Some("reader"),
            None,
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/dataset/sd-a/scenario/unknown",
            Some("writer"),
            None,
        )
        .await,
        StatusCode::FORBIDDEN
    );
}
