//! Browser-origin protection for privileged operations; never trust forwarded headers.
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use serde_json::json;

#[derive(Clone)]
struct Transport {
    https: bool,
    public_origin: Option<String>,
}

/// Configure the real transport. TLS offload needs an explicit public origin.
/// Custom embeddings serving HTTPS must call this after constructing the router.
pub fn configure_transport(
    app: Router,
    https: bool,
    public_origin: Option<&str>,
) -> Result<Router, String> {
    let public_origin = public_origin.map(validate_public_origin).transpose()?;
    Ok(app.layer(Extension(Transport {
        https,
        public_origin,
    })))
}

pub fn validate_public_origin(value: &str) -> Result<String, String> {
    normalized_origin(value)
        .map_err(|_| "invalid UI public origin (require an http(s) origin without path)".to_owned())
}

fn normalized_origin(value: &str) -> Result<String, ()> {
    if value.len() > 2048 {
        return Err(());
    }
    let url = reqwest::Url::parse(value).map_err(|_| ())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(());
    }
    Ok(url.origin().ascii_serialization())
}

pub(crate) fn is_console_resource(path: &str, method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && (path == "/ui"
            || path == "/ui/"
            || path.starts_with("/ui/assets/")
            || path == "/$/ui/context")
}

fn protected_mutation(path: &str, method: &Method) -> bool {
    if !matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return false;
    }
    let Some(rest) = path.strip_prefix("/dataset/") else {
        return false;
    };
    let Some((_, sub)) = rest.split_once('/') else {
        return false;
    };
    sub == "scenario" || sub.starts_with("scenario/")
}

fn origin_allowed(headers: &HeaderMap, uri: &Uri, transport: Option<&Transport>) -> bool {
    if headers.get_all(header::ORIGIN).iter().count() > 1
        || headers.get_all(header::HOST).iter().count() > 1
        || headers.get_all("sec-fetch-site").iter().count() > 1
    {
        return false;
    }
    if let Some(site) = headers.get("sec-fetch-site") {
        if !matches!(site.to_str(), Ok("same-origin" | "none")) {
            return false;
        }
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str().map_err(|_| ()).and_then(normalized_origin) else {
        return false;
    };
    if let Some(configured) = transport.and_then(|x| x.public_origin.as_ref()) {
        return &origin == configured;
    }
    let Some(host) = headers.get(header::HOST).and_then(|x| x.to_str().ok()) else {
        return false;
    };
    let scheme = if transport.is_some_and(|x| x.https) {
        "https"
    } else {
        "http"
    };
    if uri.scheme_str().is_some_and(|s| s != scheme) {
        return false;
    }
    if let Some(authority) = uri.authority() {
        let actual = normalized_origin(&format!("{scheme}://{authority}"));
        let requested = normalized_origin(&format!("{scheme}://{host}"));
        if actual.is_err() || actual != requested {
            return false;
        }
    }
    normalized_origin(&format!("{scheme}://{host}")).is_ok_and(|expected| expected == origin)
}

pub(crate) async fn same_origin_guard(req: Request, next: Next) -> Response {
    if protected_mutation(req.uri().path(), req.method())
        && !origin_allowed(
            req.headers(),
            req.uri(),
            req.extensions().get::<Transport>(),
        )
    {
        return (StatusCode::FORBIDDEN, Json(json!({"error":{
            "code":"CrossOriginWrite", "message":"此操作要求同源浏览器上下文；代理部署请配置公开Origin"
        }}))).into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ch_origin_001_origin_scheme_host_and_port_are_bound() {
        // CH-024/030: strict origin, with trusted TLS/proxy deployment configuration.
        let uri: Uri = "/dataset/a/scenario/patch".parse().unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "console.test:3170".parse().unwrap());
        h.insert(header::ORIGIN, "http://console.test:3170".parse().unwrap());
        assert!(origin_allowed(&h, &uri, None));
        for origin in [
            "https://console.test:3170",
            "http://console.test:3171",
            "http://evil.test",
            "null",
        ] {
            h.insert(header::ORIGIN, origin.parse().unwrap());
            assert!(!origin_allowed(&h, &uri, None));
        }
        h.insert(header::ORIGIN, "https://ops.example".parse().unwrap());
        let tls_proxy = Transport {
            https: false,
            public_origin: Some("https://ops.example".into()),
        };
        assert!(origin_allowed(&h, &uri, Some(&tls_proxy)));
        h.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(!origin_allowed(&h, &uri, Some(&tls_proxy)));
        h.remove(header::ORIGIN);
        assert!(!origin_allowed(&h, &uri, None));
        h.remove("sec-fetch-site");
        assert!(origin_allowed(&h, &uri, None));
    }
    #[test]
    fn ch_origin_002_public_origin_rejects_non_origin_and_credentials() {
        // CH-030: configuration is an origin, not an arbitrary URL or forwarded hint.
        for text in [
            "file:///tmp",
            "https://user:pw@host",
            "https://host/path",
            "https://host?q=1",
            "null",
        ] {
            assert!(normalized_origin(text).is_err());
        }
        assert_eq!(
            normalized_origin("https://HOST:443/").unwrap(),
            "https://host"
        );
    }
}
