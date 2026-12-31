use axum::body::Body;
use axum::http::header::{HeaderName, HeaderValue, LINK};
use axum::http::Request;
use axum::middleware::Next;
use axum::response::Response;

const HEADER_DEPRECATION: &str = "deprecation";
const HEADER_X_RENA_DEPRECATED: &str = "x-rena-deprecated";
const LEGACY_MCP_LINK: &str = "</mcp>; rel=\"successor-version\"";
const LEGACY_MCP_NOTICE: &str =
    "Legacy /dataset/{ds}/mcp is deprecated and will be removed in a future release; migrate to unified /mcp";

fn extract_dataset_segment(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/dataset/")?;
    let ds = rest.split('/').next()?;
    if ds.is_empty() {
        None
    } else {
        Some(ds)
    }
}

fn attach_deprecation_headers(resp: &mut Response, link_value: &str, notice: &str) {
    let headers = resp.headers_mut();
    headers.insert(
        HeaderName::from_static(HEADER_DEPRECATION),
        HeaderValue::from_static("true"),
    );
    if let Ok(val) = HeaderValue::from_str(link_value) {
        headers.insert(LINK, val);
    }
    if let Ok(val) = HeaderValue::from_str(notice) {
        headers.insert(HeaderName::from_static(HEADER_X_RENA_DEPRECATED), val);
    }
}

/// Marks legacy `/dataset/{ds}/mcp` responses as formally deprecated in favor of unified `/mcp`.
pub async fn legacy_mcp_deprecation_middleware(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    tracing::warn!(
        target: "rena_fuseki::deprecation",
        route = %path,
        successor = "/mcp",
        "legacy /dataset/{{ds}}/mcp route is deprecated; migrate to unified /mcp"
    );
    let mut resp = next.run(req).await;
    attach_deprecation_headers(&mut resp, LEGACY_MCP_LINK, LEGACY_MCP_NOTICE);
    resp
}

/// Marks legacy `/dataset/{ds}/scenario*` responses as formally deprecated in favor of `/v1/api/lo/v1/datasets/{ds}/refs`.
pub async fn legacy_scenario_deprecation_middleware(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let ds = extract_dataset_segment(&path).unwrap_or("default");
    let successor = format!("/v1/api/lo/v1/datasets/{ds}/refs");
    let link_value = format!("<{successor}>; rel=\"successor-version\"");
    let notice = format!(
        "Legacy /dataset/{ds}/scenario* route is deprecated and will be removed in a future release; migrate to {successor}"
    );
    tracing::warn!(
        target: "rena_fuseki::deprecation",
        route = %path,
        successor = %successor,
        "legacy /dataset/{{ds}}/scenario* route is deprecated; migrate to unified Living Ontology refs API"
    );
    let mut resp = next.run(req).await;
    attach_deprecation_headers(&mut resp, &link_value, &notice);
    resp
}
