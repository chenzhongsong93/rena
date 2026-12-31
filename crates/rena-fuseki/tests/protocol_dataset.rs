//! InProc HTTP regression for ISSUE-RENA-003; design §3/§7.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use tower::ServiceExt;

fn app(union: bool) -> Router {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for label in ["D", "A", "B", "C", "O"] {
        tx.insert(&Quad {
            s: Term::NamedNode(NamedNode::new(format!("urn:item:{label}"))),
            p: NamedNode::new("urn:kind"),
            o: Term::NamedNode(NamedNode::new(format!("urn:value:{label}"))),
            g: (label != "D").then(|| NamedNode::new(format!("urn:probe:{label}"))),
        })
        .unwrap();
    }
    tx.commit().unwrap();
    rena_fuseki::build_router_with_options(
        HashMap::from([("ds".into(), ds)]),
        Vec::new(),
        if union {
            HashSet::from(["ds".into()])
        } else {
            HashSet::new()
        },
    )
}

async fn request(
    app: &Router,
    mode: usize,
    params: &[(&str, &str)],
    query: &str,
) -> (StatusCode, String) {
    let mut encoded = reqwest::Url::parse("http://local/dataset/ds/query").unwrap();
    {
        let mut pairs = encoded.query_pairs_mut();
        for (k, v) in params {
            pairs.append_pair(k, v);
        }
        if mode != 1 {
            pairs.append_pair("query", query);
        }
    }
    let encoded_params = encoded.query().unwrap_or("").to_string();
    let (method, uri, ct, body) = match mode {
        0 => (
            "GET",
            format!("{}?{}", encoded.path(), encoded_params),
            "",
            String::new(),
        ),
        1 => (
            "POST",
            format!("{}?{}", encoded.path(), encoded_params),
            "application/sparql-query",
            query.to_string(),
        ),
        _ => (
            "POST",
            encoded.path().to_string(),
            "application/x-www-form-urlencoded",
            encoded_params,
        ),
    };
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap(),
    )
}

async fn values(
    app: &Router,
    mode: usize,
    params: &[(&str, &str)],
    query: &str,
) -> BTreeSet<String> {
    let (status, body) = request(app, mode, params, query).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    json["results"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["v"]["value"].as_str().unwrap().to_string())
        .collect()
}
fn expected(labels: &[&str]) -> BTreeSet<String> {
    labels.iter().map(|s| format!("urn:value:{s}")).collect()
}

// Covers design §7 003: A/B/C/O, repeated parameters, overriding FROM/NAMED,
// default-only/named-only/both, graph constants/variables, nested query, both unions.
#[tokio::test]
async fn protocol_dataset_selection_all_transports_and_union_modes() {
    for union in [false, true] {
        let app = app(union);
        for mode in 0..3 {
            let (status, body) = request(
                &app,
                mode,
                &[
                    ("named-graph-uri", "urn:probe:A"),
                    ("named-graph-uri", "urn:probe:A"),
                ],
                "SELECT ?v WHERE { GRAPH ?g { ?s <urn:kind> ?v } }",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap()["results"]["bindings"]
                    .as_array()
                    .unwrap()
                    .len(),
                1,
                "repeated graph IRI defines one graph: {body}"
            );
            let default = [
                ("default-graph-uri", "urn:probe:A"),
                ("default-graph-uri", "urn:probe:C"),
            ];
            let named = [
                ("named-graph-uri", "urn:probe:A"),
                ("named-graph-uri", "urn:probe:C"),
            ];
            assert_eq!(
                values(&app, mode, &[], "SELECT ?v WHERE { ?s <urn:kind> ?v }").await,
                expected(if union {
                    &["D", "A", "B", "C", "O"]
                } else {
                    &["D"]
                })
            );
            assert_eq!(values(&app,mode,&default,"SELECT ?v FROM <urn:probe:B> FROM NAMED <urn:probe:O> WHERE { ?s <urn:kind> ?v }").await,expected(&["A","C"]));
            assert_eq!(
                values(
                    &app,
                    mode,
                    &default,
                    "SELECT ?v WHERE { GRAPH ?g { ?s <urn:kind> ?v } }"
                )
                .await,
                expected(&[])
            );
            assert_eq!(
                values(&app, mode, &named, "SELECT ?v WHERE { ?s <urn:kind> ?v }").await,
                expected(&[])
            );
            assert_eq!(
                values(
                    &app,
                    mode,
                    &named,
                    "SELECT ?v FROM NAMED <urn:probe:B> WHERE { GRAPH ?g { ?s <urn:kind> ?v } }"
                )
                .await,
                expected(&["A", "C"])
            );
            assert_eq!(
                values(
                    &app,
                    mode,
                    &named,
                    "SELECT ?v WHERE { GRAPH <urn:probe:B> { ?s <urn:kind> ?v } }"
                )
                .await,
                expected(&[])
            );
            assert_eq!(
                values(
                    &app,
                    mode,
                    &named,
                    "SELECT ?v WHERE { { SELECT ?v WHERE { GRAPH ?g { ?s <urn:kind> ?v } } } }"
                )
                .await,
                expected(&["A", "C"])
            );
            assert_eq!(
                values(
                    &app,
                    mode,
                    &named,
                    "SELECT ?v WHERE { { SELECT ?v WHERE { ?s <urn:kind> ?v } } }"
                )
                .await,
                expected(&[])
            );
            assert_eq!(values(&app,mode,&named,"SELECT ?v WHERE { { SELECT ?v WHERE { GRAPH <urn:probe:B> { ?s <urn:kind> ?v } } } }").await,expected(&[]));
            assert_eq!(
                values(
                    &app,
                    mode,
                    &default,
                    "SELECT ?v WHERE { { SELECT ?v WHERE { ?s <urn:kind> ?v } } }"
                )
                .await,
                expected(&["A", "C"])
            );
            let both = [
                ("default-graph-uri", "urn:probe:B"),
                ("named-graph-uri", "urn:probe:A"),
            ];
            assert_eq!(
                values(&app, mode, &both, "SELECT ?v WHERE { ?s <urn:kind> ?v }").await,
                expected(&["B"])
            );
            assert_eq!(
                values(
                    &app,
                    mode,
                    &both,
                    "SELECT ?v WHERE { GRAPH ?g { ?s <urn:kind> ?v } }"
                )
                .await,
                expected(&["A"])
            );
            let (status, body) = request(
                &app,
                mode,
                &named,
                "ASK WHERE { GRAPH <urn:probe:B> { ?s <urn:kind> ?v } }",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap()["boolean"],
                false
            );
            let (status, body) = request(
                &app,
                mode,
                &named,
                "ASK WHERE { GRAPH <urn:probe:A> { ?s <urn:kind> ?v } }",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap()["boolean"],
                true
            );
            let (status, body) = request(
                &app,
                mode,
                &default,
                "CONSTRUCT { ?s <urn:kind> ?v } WHERE { ?s <urn:kind> ?v }",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body.contains("urn:item:A"), "{body}");
            assert!(body.contains("urn:item:C"), "{body}");
            assert!(!body.contains("urn:item:B"), "{body}");
        }
    }
}

// Covers design §7 003 invalid IRI fail-closed.
#[tokio::test]
async fn protocol_dataset_invalid_iris_are_bad_requests() {
    let app = app(true);
    for mode in 0..3 {
        for iri in [
            "",
            "relative",
            "_:blank",
            "urn:bad space",
            "<urn:A>",
            "urn:bad%GG",
        ] {
            let (status, body) =
                request(&app, mode, &[("named-graph-uri", iri)], "ASK { ?s ?p ?o }").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{mode} {iri}: {body}");
        }
    }
}

// Covers design §7 003 version pin combined with protocol selection.
#[tokio::test]
async fn protocol_dataset_selection_respects_pinned_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let ds = rena_storage::DiskDataset::open(dir.path(), 1).unwrap();
    let quad = |label: &str| Quad {
        s: Term::NamedNode(NamedNode::new(format!("urn:item:{label}"))),
        p: NamedNode::new("urn:kind"),
        o: Term::NamedNode(NamedNode::new(format!("urn:value:{label}"))),
        g: Some(NamedNode::new("urn:probe:A")),
    };
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("A")).unwrap();
    tx.commit().unwrap();
    let ticket = ds.pin_snapshot().unwrap();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&quad("B")).unwrap();
    tx.commit().unwrap();
    let app = rena_fuseki::build_router_with_options(
        HashMap::from([("ds".into(), ds)]),
        Vec::new(),
        HashSet::from(["ds".into()]),
    );
    let ticket_id = ticket.id.to_string();
    for mode in 0..3 {
        let params = [
            ("version", ticket_id.as_str()),
            ("default-graph-uri", "urn:probe:A"),
        ];
        assert_eq!(
            values(&app, mode, &params, "SELECT ?v WHERE { ?s <urn:kind> ?v }").await,
            expected(&["A"])
        );
        let params = [
            ("version", ticket_id.as_str()),
            ("named-graph-uri", "urn:probe:A"),
        ];
        assert_eq!(
            values(
                &app,
                mode,
                &params,
                "SELECT ?v WHERE { GRAPH ?g { ?s <urn:kind> ?v } }"
            )
            .await,
            expected(&["A"])
        );
        assert_eq!(
            values(
                &app,
                mode,
                &[("default-graph-uri", "urn:probe:A")],
                "SELECT ?v WHERE { ?s <urn:kind> ?v }"
            )
            .await,
            expected(&["A", "B"])
        );
        let (status, _) = request(
            &app,
            mode,
            &[("version", "999999"), ("named-graph-uri", "urn:probe:A")],
            "ASK { GRAPH ?g { ?s ?p ?o } }",
        )
        .await;
        assert_eq!(status, StatusCode::GONE);
    }
}

// Covers design §3 invalid encoding and singleton parameter conflicts.
#[tokio::test]
async fn protocol_dataset_ambiguous_or_malformed_parameters_are_rejected() {
    let app = app(true);
    for (method, uri, ct, body) in [
        (
            "GET",
            "/dataset/ds/query?query=ASK%7B%7D&named-graph-uri=urn%3AA%GG",
            "",
            "",
        ),
        (
            "GET",
            "/dataset/ds/query?query=ASK%7B%7D&named-graph-uri=%FF",
            "",
            "",
        ),
        (
            "GET",
            "/dataset/ds/query?query=ASK%7B%7D&query=ASK%7B%7D",
            "",
            "",
        ),
        (
            "POST",
            "/dataset/ds/query?query=ASK%7B%7D",
            "application/sparql-query",
            "ASK{}",
        ),
        (
            "POST",
            "/dataset/ds/query?version=1",
            "application/x-www-form-urlencoded",
            "query=ASK%7B%7D&version=2",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", ct)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
    }
}

// Covers design §7 003 auth/Read ACL: dataset parameters do not bypass middleware.
#[tokio::test]
async fn protocol_dataset_preserves_auth_and_read_acl() {
    use axum::http::HeaderMap;
    use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser};
    use std::sync::Arc;
    struct Auth;
    impl AuthPolicy for Auth {
        fn verify(&self, headers: &HeaderMap) -> Result<(), String> {
            self.authenticate(headers).map(|_| ())
        }
        fn authenticate(&self, headers: &HeaderMap) -> Result<VerifiedUser, String> {
            match headers.get("authorization").and_then(|h| h.to_str().ok()) {
                Some("Bearer reader") => Ok(VerifiedUser {
                    tenant: "default".into(),
                    user: "reader".into(),
                }),
                Some("Bearer denied") => Ok(VerifiedUser {
                    tenant: "default".into(),
                    user: "denied".into(),
                }),
                Some("Bearer tenant") => Ok(VerifiedUser {
                    tenant: "other".into(),
                    user: "reader".into(),
                }),
                _ => Err("invalid credentials".into()),
            }
        }
    }
    struct Acl;
    impl AclPolicy for Acl {
        fn authorize(&self, tenant: &str, user: &str, ds: &str, op: Op) -> bool {
            tenant == "default" && user == "reader" && ds == "ds" && op == Op::Read
        }
    }
    let app = rena_fuseki::build_router_full_with_acl(
        HashMap::from([
            ("ds".into(), MemoryDataset::new(1)),
            ("other".into(), MemoryDataset::new(1)),
        ]),
        Vec::new(),
        HashSet::new(),
        None,
        false,
        Some(Arc::new(Auth)),
        None,
        Some(Arc::new(Acl)),
    );
    for (token, ds, status) in [
        ("", "ds", StatusCode::UNAUTHORIZED),
        ("invalid", "ds", StatusCode::UNAUTHORIZED),
        ("reader", "ds", StatusCode::OK),
        ("denied", "ds", StatusCode::FORBIDDEN),
        ("tenant", "ds", StatusCode::FORBIDDEN),
        ("reader", "other", StatusCode::FORBIDDEN),
    ] {
        for mode in 0..3 {
            let params = "named-graph-uri=urn%3Aprobe%3AA";
            let (method, uri, ct, body) = match mode {
                0 => (
                    "GET",
                    format!("/dataset/{ds}/query?{params}&query=ASK%7B%7D"),
                    "",
                    "",
                ),
                1 => (
                    "POST",
                    format!("/dataset/{ds}/query?{params}"),
                    "application/sparql-query",
                    "ASK{}",
                ),
                _ => (
                    "POST",
                    format!("/dataset/{ds}/query"),
                    "application/x-www-form-urlencoded",
                    "named-graph-uri=urn%3Aprobe%3AA&query=ASK%7B%7D",
                ),
            };
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("content-type", ct)
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                status,
                "mode={mode},user={token},ds={ds}"
            );
        }
    }
}
