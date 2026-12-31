// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-001..005 (T-05)
// 覆盖:§dataset-service#RENA-DATASET-RLS-01 RLS-INT-002..004 (T-05)
// 覆盖:§agent-access#RENA-AA-RLS-01 RLS-INT-005 (T-05)

use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn ensure_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind loopback")
        .local_addr()
        .unwrap()
        .port()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn client() -> Client {
    ensure_no_proxy();
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
        .unwrap()
}

async fn spawn_rls_rena() -> (ChildGuard, String) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let child = Command::new(bin)
        .args([
            "serve",
            "--port",
            &port.to_string(),
            "--auth",
            "admin:pw",
            "--auth",
            "east:pw",
            "--auth",
            "agent:pw",
            "--auth",
            "proxy:pw",
            "--auth-principal",
            "admin=system_admin:admin",
            "--auth-principal",
            "east=human_author:author",
            "--auth-principal",
            "agent=autonomous_agent:agent",
            "--auth-principal",
            "proxy=trusted_platform_proxy:author",
            "--auth-markings",
            "east=allow=DEPT_EAST",
            "--auth-markings",
            "agent=allow=DEPT_EAST",
            "--auth-markings",
            "proxy=allow=DEPT_EAST,DEPT_SOUTH;deny=DENY_FLOOR_PRICE",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rena");
    let mut guard = ChildGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let c = client();
    for _ in 0..150 {
        if let Ok(Some(st)) = guard.0.try_wait() {
            panic!("rena exited early: {st}");
        }
        if c.get(format!("{base}/v1/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().as_u16() == 200)
        {
            return (guard, base);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("rena health timeout");
}

async fn seed_and_enable_markings(c: &Client, base: &str) {
    let r = c
        .put(format!("{base}/v1/api/lo/v1/datasets/default/schema"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "payload": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/supply#> .\nex:OpsUnit <http://www.w3.org/2000/01/rdf-schema#subClassOf> rmeta:Perspective .",
            "format": "turtle",
            "authority_mode": "rena"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "schema failed: {}",
        r.text().await.unwrap()
    );

    let can_ref = c
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical"
        ))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    let can_etag = can_ref
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("\"canonical:0\"")
        .to_string();
    let r = c
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical/sparql"
        ))
        .basic_auth("admin", Some("pw"))
        .header("If-Match", &can_etag)
        .json(&json!({
            "update": "PREFIX ex: <https://example.org/supply#> INSERT DATA { ex:WhEast ex:stock 100 . ex:WhSouth ex:stock 250 . ex:WhEast ex:floorPrice 98 . GRAPH <urn:secret:south> { ex:Plan ex:v 1 . } }"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "seed failed: {}",
        r.text().await.unwrap()
    );

    let r = c
        .post(format!("{base}/dataset/default/update"))
        .basic_auth("admin", Some("pw"))
        .header("Content-Type", "application/sparql-update")
        .body("PREFIX ex: <https://example.org/supply#> INSERT DATA { GRAPH <urn:secret:south> { ex:Plan ex:v 1 . } }")
        .send()
        .await
        .unwrap();
    assert!(
        r.status().is_success(),
        "named graph seed failed: {} {}",
        r.status(),
        r.text().await.unwrap()
    );

    let r = c
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/admin/markings"
        ))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "marking_policy_enabled": true,
            "rules": [
                { "target": { "kind": "named_graph", "graph_iri": "urn:secret:south" }, "required_markings": ["DEPT_SOUTH"], "denied_markings": [] },
                { "target": { "kind": "entity", "entity_iri": "https://example.org/supply#WhSouth" }, "required_markings": ["DEPT_SOUTH"], "denied_markings": [] },
                { "target": { "kind": "predicate", "predicate_iri": "https://example.org/supply#floorPrice" }, "required_markings": ["DEPT_EAST"], "denied_markings": ["DENY_FLOOR_PRICE"] }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "markings failed: {}",
        r.text().await.unwrap()
    );
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-002 (T-05)
#[tokio::test]
async fn rls_int_002_fuseki_default_deny_blocks_all_unmediated_endpoints_and_export() {
    let (_g, base) = spawn_rls_rena().await;
    let c = client();
    seed_and_enable_markings(&c, &base).await;

    // Even SystemAdmin is blocked from HTTP /export when marking policy is active (CHK023).
    let exp = c
        .get(format!("{base}/dataset/default/export"))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(exp.status(), StatusCode::FORBIDDEN);
    let body: Value = exp.json().await.unwrap();
    assert_eq!(
        body["error"]["code"],
        "direct_unmediated_endpoint_forbidden"
    );

    // All non-whitelisted Fuseki endpoints return 403 direct_unmediated_endpoint_forbidden.
    for (method, path) in [
        ("GET", "/dataset/default/export"),
        ("POST", "/dataset/default/shacl"),
        ("GET", "/dataset/default/agent/stream"),
        ("GET", "/dataset/default/agent/memory/context"),
        ("GET", "/dataset/default/agent/proposals"),
        ("GET", "/dataset/default/oag/tools"),
        ("POST", "/dataset/default/mcp"),
        ("GET", "/dataset/default/explain"),
        ("GET", "/dataset/default/ec/intervals"),
        ("GET", "/dataset/default/service-description"),
        ("GET", "/dataset/default/sparql"),
        ("POST", "/dataset/default/update"),
        ("PUT", "/dataset/default/data?default"),
    ] {
        let builder = match method {
            "GET" => c.get(format!("{base}{path}")),
            "POST" => c.post(format!("{base}{path}")).body(""),
            "PUT" => c.put(format!("{base}{path}")).body(""),
            _ => unreachable!(),
        };
        let resp = builder.basic_auth("east", Some("pw")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "{method} {path} must be 403"
        );
        let j: Value = resp.json().await.unwrap();
        assert_eq!(
            j["error"]["code"], "direct_unmediated_endpoint_forbidden",
            "{method} {path}: {j}"
        );
    }

    // Whitelisted /sparql and read-only GSP GET /data work with RLS filtering.
    let q = c
        .get(format!("{base}/dataset/default/sparql"))
        .query(&[("query", "SELECT ?s ?p ?o WHERE { ?s ?p ?o }")])
        .basic_auth("east", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(q.status(), StatusCode::OK);
    let txt = q.text().await.unwrap();
    assert!(txt.contains("WhEast"), "expected WhEast: {txt}");
    assert!(!txt.contains("WhSouth"), "leaked WhSouth: {txt}");

    let gsp_hidden = c
        .get(format!("{base}/dataset/default/data"))
        .query(&[("graph", "urn:secret:south")])
        .basic_auth("east", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(gsp_hidden.status(), StatusCode::NOT_FOUND);
    let hidden_body = gsp_hidden.text().await.unwrap();

    let gsp_absent = c
        .get(format!("{base}/dataset/default/data"))
        .query(&[("graph", "urn:secret:south")])
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(gsp_absent.status(), StatusCode::OK);

    // Byte-identical 404 oracle-free check against an actually absent graph.
    let gsp_truly_absent = c
        .get(format!("{base}/dataset/default/data"))
        .query(&[("graph", "urn:secret:never-existed")])
        .basic_auth("east", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(gsp_truly_absent.status(), StatusCode::NOT_FOUND);
    let absent_body = gsp_truly_absent.text().await.unwrap();
    assert_eq!(
        hidden_body.replace("urn:secret:south", "<G>"),
        absent_body.replace("urn:secret:never-existed", "<G>")
    );
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-003 (T-05)
#[tokio::test]
async fn rls_int_003_marking_delegation_header_enforces_trusted_proxy_and_never_escalates() {
    let (_g, base) = spawn_rls_rena().await;
    let c = client();
    seed_and_enable_markings(&c, &base).await;

    // Non-proxy rejected 403 untrusted_marking_delegation on both apiserver and Fuseki.
    for path in [
        "/v1/api/lo/v1/datasets/default/refs/canonical/sparql?query=SELECT%20*%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
        "/dataset/default/sparql?query=SELECT%20*%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
    ] {
        for user in ["agent", "east"] {
            let r = c
                .get(format!("{base}{path}"))
                .basic_auth(user, Some("pw"))
                .header("X-Rena-Principal-Markings", "allow=DEPT_SOUTH")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{user} {path}");
            let j: Value = r.json().await.unwrap();
            assert_eq!(j["error"]["code"], "untrusted_marking_delegation");
        }
    }

    // TrustedPlatformProxy can shrink allow=DEPT_EAST, cannot strip own deny=DENY_FLOOR_PRICE.
    let r = c
        .get(format!("{base}/dataset/default/sparql"))
        .query(&[("query", "SELECT ?s ?p ?o WHERE { ?s ?p ?o }")])
        .basic_auth("proxy", Some("pw"))
        .header("X-Rena-Principal-Markings", "allow=DEPT_EAST")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let txt = r.text().await.unwrap();
    assert!(txt.contains("WhEast"), "expected WhEast: {txt}");
    assert!(
        !txt.contains("WhSouth"),
        "proxy allow shrinkage failed: {txt}"
    );
    assert!(!txt.contains("floorPrice"), "proxy deny stripped: {txt}");

    // Malformed marking header rejected 400.
    let bad = c
        .get(format!("{base}/dataset/default/sparql"))
        .query(&[("query", "ASK {}")])
        .basic_auth("proxy", Some("pw"))
        .header("X-Rena-Principal-Markings", "invalid_syntax")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

// 覆盖:§agent-access#RENA-AA-RLS-01 RLS-INT-005 (T-05)
#[tokio::test]
async fn rls_int_005_oag_guard_blocks_urn_rena_lo_without_marking_policy() {
    let (_g, base) = spawn_rls_rena().await;
    let c = client();
    // Only seed schema (creates urn:rena:lo:* graphs) WITHOUT enabling marking policy.
    let r = c
        .put(format!("{base}/v1/api/lo/v1/datasets/default/schema"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "payload": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .",
            "format": "turtle",
            "authority_mode": "rena"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // AutonomousAgent must be blocked from legacy /dataset/default/mcp and /oag/tools.
    let oag = c
        .get(format!("{base}/dataset/default/oag/tools"))
        .basic_auth("agent", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(oag.status(), StatusCode::FORBIDDEN);
}
