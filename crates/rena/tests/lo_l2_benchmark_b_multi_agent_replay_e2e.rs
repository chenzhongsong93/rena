// 覆盖:§causal-execution#RENA-CE-L2-01,02,07 E2E-BENCH-B (T-13)
// 注：`MA-B02`（并发病态复现元测试）由 `crates/rena-lo-evolve/tests/concurrent_cas_pathology_meta_test.rs` 承载，此处互证子进程黑盒并发、Oracle-Free 与冷重启/全新库逐字节确定性回放。

use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use tempfile::TempDir;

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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn crash(mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn http_client() -> Client {
    ensure_no_proxy();
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(20))
        .no_proxy()
        .build()
        .expect("reqwest client")
}

async fn spawn_disk_rena(dir: &Path, auth_args: &[String]) -> (ChildGuard, String) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let mut args = vec![
        "serve".to_string(),
        "--storage".into(),
        "disk".into(),
        "--dir".into(),
        dir.to_str().expect("utf8 path").to_string(),
        "--port".into(),
        port.to_string(),
    ];
    args.extend(auth_args.iter().cloned());

    let child = Command::new(bin)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rena disk server");
    let mut guard = ChildGuard(Some(child));
    let base = format!("http://127.0.0.1:{port}");
    let c = http_client();
    for _ in 0..180 {
        if let Ok(Some(st)) = guard.0.as_mut().unwrap().try_wait() {
            panic!("rena exited early ({st}) on dir {}", dir.display());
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
    panic!("rena disk server health timeout on {base}");
}

fn build_twenty_agent_auth_args() -> Vec<String> {
    let mut args = vec![
        "--auth".into(),
        "admin:pw".into(),
        "--auth-principal".into(),
        "admin=system_admin:admin".into(),
    ];
    for i in 0..20 {
        let user = format!("ag{i}");
        let dept = i % 4;
        args.push("--auth".into());
        args.push(format!("{user}:pw"));
        args.push("--auth-principal".into());
        args.push(format!("{user}=human_author:author"));
        args.push("--auth-markings".into());
        args.push(format!("{user}=allow=DEPT_{dept}"));
    }
    args
}

async fn seed_multi_agent_schema_and_markings(c: &Client, base: &str) {
    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex:    <https://example.org/ma#> .
ex:AgentUnit rdfs:subClassOf rmeta:Perspective .
ex:counter a rdfs:Property .
ex:deptSecret a rdfs:Property .
"#;
    let r = c
        .put(format!("{base}/v1/api/lo/v1/datasets/default/schema"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "schema: {}",
        r.text().await.unwrap()
    );

    let mut rules = Vec::new();
    for d in 0..4 {
        rules.push(json!({
            "target": { "kind": "named_graph", "graph_iri": format!("urn:tenant:dept{d}") },
            "required_markings": [format!("DEPT_{d}")],
            "denied_markings": []
        }));
    }
    let mk = c
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/admin/markings"
        ))
        .basic_auth("admin", Some("pw"))
        .json(&json!({ "marking_policy_enabled": true, "rules": rules }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        mk.status(),
        StatusCode::OK,
        "markings: {}",
        mk.text().await.unwrap()
    );

    let mut upd = String::from(
        "PREFIX ex: <https://example.org/ma#> INSERT DATA { ex:Shared ex:counter 0 . ",
    );
    for d in 0..4 {
        upd.push_str(&format!(
            "GRAPH <urn:tenant:dept{d}> {{ ex:Secret_{d} ex:deptSecret \"priv-dept-{d}\" . }} "
        ));
    }
    upd.push('}');
    let r = c
        .post(format!("{base}/dataset/default/update"))
        .basic_auth("admin", Some("pw"))
        .header("Content-Type", "application/sparql-update")
        .body(upd)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "seed update: {}", r.status());
}

fn sha256_str(s: &str) -> String {
    rena_sparql::crypto::sha256_hex(s.as_bytes())
}

fn canonical_nquads_digest(raw: &str, strip_wall_clock_ms: bool) -> String {
    let mut lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| {
            if !strip_wall_clock_ms {
                return true;
            }
            !l.contains("urn:rena:lo:sys#branchCreatedAtMs")
                && !l.contains("urn:rena:lo:sys#branchExpiresAtMs")
                && !l.contains("urn:rena:lo:sys#feedTsMs")
                && !l.contains("urn:rena:lo:sys#proposedAtMs")
        })
        .collect();
    lines.sort_unstable();
    sha256_str(&lines.join("\n"))
}

// 覆盖:§causal-execution#RENA-CE-L2-01,02,07 MA-B01 (T-13)
#[tokio::test]
async fn ma_b01_twenty_concurrent_agents_cas_conflicts_and_rls_isolation() {
    let dir = TempDir::new().unwrap();
    let auth_args = build_twenty_agent_auth_args();
    let (_g, base) = spawn_disk_rena(dir.path(), &auth_args).await;
    let c = http_client();
    seed_multi_agent_schema_and_markings(&c, &base).await;

    // Create a shared writable branch for all 20 agents.
    let fork = c
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical:fork"
        ))
        .basic_auth("admin", Some("pw"))
        .json(&json!({ "kind": "branch", "name": "shared-world", "persistent": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        fork.status(),
        StatusCode::OK,
        "fork: {}",
        fork.text().await.unwrap()
    );
    let initial_etag = fork
        .headers()
        .get("etag")
        .expect("fork etag")
        .to_str()
        .unwrap()
        .to_string();

    let wins = Arc::new(AtomicUsize::new(0));
    let conflicts = Arc::new(AtomicUsize::new(0));
    let precond = Arc::new(AtomicUsize::new(0));
    let leaks = Arc::new(AtomicUsize::new(0));
    let winning_ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let barrier = Arc::new(Barrier::new(20));

    let mut handles = Vec::new();
    for i in 0..20usize {
        let base_c = base.clone();
        let init_etag = initial_etag.clone();
        let wins = Arc::clone(&wins);
        let conflicts = Arc::clone(&conflicts);
        let precond = Arc::clone(&precond);
        let leaks = Arc::clone(&leaks);
        let winning_ops = Arc::clone(&winning_ops);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let cli = http_client();
                let user = format!("ag{i}");
                let my_dept = i % 4;
                bar.wait();

                // 10 mixed rounds per agent = 200 total concurrent rounds.
                let mut my_known_etag = init_etag.clone();
                for round in 0..10usize {
                    // Round 0: intentionally missing If-Match on canonical -> must yield 428 Precondition Required.
                    if round == 0 {
                        let resp = cli
                            .post(format!("{base_c}/v1/api/lo/v1/datasets/default/commit"))
                            .basic_auth(&user, Some("pw"))
                            .json(&json!({
                                "ref": { "kind": "canonical" },
                                "adds": [{
                                    "s": { "kind": "iri", "value": format!("https://example.org/ma#Missing_{i}") },
                                    "p": "https://example.org/ma#note",
                                    "o": { "kind": "literal", "lexical": "should_fail_428" }
                                }]
                            }))
                            .send()
                            .await
                            .unwrap();
                        assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED, "round 0 missing If-Match on canonical must be 428");
                        precond.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    // RLS read check across all graphs.
                    let q = cli
                        .get(format!("{base_c}/dataset/default/sparql"))
                        .query(&[("query", "SELECT ?g ?s ?o WHERE { GRAPH ?g { ?s <https://example.org/ma#deptSecret> ?o } }")])
                        .basic_auth(&user, Some("pw"))
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(q.status(), StatusCode::OK);
                    let qtxt = q.text().await.unwrap();
                    for other_d in 0..4 {
                        if other_d != my_dept && qtxt.contains(&format!("priv-dept-{other_d}")) {
                            leaks.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    // Attempt CAS commit using either stale initial_etag (odd rounds) or freshest fetched etag (even).
                    let use_etag = if round % 2 == 1 {
                        init_etag.clone()
                    } else {
                        let gr = cli
                            .get(format!("{base_c}/v1/api/lo/v1/datasets/default/refs/shared-world"))
                            .basic_auth(&user, Some("pw"))
                            .send()
                            .await
                            .unwrap();
                        if let Some(tag) = gr.headers().get("etag").and_then(|v| v.to_str().ok()) {
                            my_known_etag = tag.to_string();
                        }
                        my_known_etag.clone()
                    };
                    let op_id = format!("ag{i}_r{round}");
                    let cm = cli
                        .post(format!("{base_c}/v1/api/lo/v1/datasets/default/commit"))
                        .basic_auth(&user, Some("pw"))
                        .json(&json!({
                            "ref": { "kind": "branch", "name": "shared-world" },
                            "cas": { "head_digest": use_etag.trim_matches('"') },
                            "adds": [{
                                "s": { "kind": "iri", "value": format!("https://example.org/ma#Op_{op_id}") },
                                "p": "https://example.org/ma#actor",
                                "o": { "kind": "literal", "lexical": &user }
                            }]
                        }))
                        .send()
                        .await
                        .unwrap();
                    match cm.status() {
                        StatusCode::OK => {
                            wins.fetch_add(1, Ordering::Relaxed);
                            if let Some(tag) = cm.headers().get("etag").and_then(|v| v.to_str().ok()) {
                                my_known_etag = tag.to_string();
                            }
                            winning_ops.lock().unwrap().push(op_id);
                        }
                        StatusCode::CONFLICT => {
                            conflicts.fetch_add(1, Ordering::Relaxed);
                        }
                        other => {
                            let body = cm.text().await.unwrap_or_default();
                            panic!("unexpected commit status {other} for {op_id}: {body}");
                        }
                    }
                }
            });
        }));
    }
    for h in handles {
        h.join().expect("agent thread must not panic");
    }

    assert_eq!(
        precond.load(Ordering::Relaxed),
        20,
        "all 20 agents must hit 428 on missing If-Match"
    );
    assert_eq!(
        leaks.load(Ordering::Relaxed),
        0,
        "zero cross-tenant RLS leaks permitted"
    );
    let win_list = winning_ops.lock().unwrap().clone();
    assert!(
        wins.load(Ordering::Relaxed) >= 1 && conflicts.load(Ordering::Relaxed) >= 1,
        "expected both CAS winners and 409 conflicts, got wins={} conflicts={}",
        wins.load(Ordering::Relaxed),
        conflicts.load(Ordering::Relaxed)
    );
    assert_eq!(win_list.len(), wins.load(Ordering::Relaxed));

    // Verify exact winning ops exist on shared-world (0 lost updates, 0 428 ghost writes).
    let check = c
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/shared-world/sparql"
        ))
        .query(&[(
            "query",
            "SELECT ?s WHERE { ?s <https://example.org/ma#actor> ?a }",
        )])
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(check.status(), StatusCode::OK);
    let check_txt = check.text().await.unwrap();
    let found_ops: BTreeSet<String> = win_list
        .iter()
        .filter(|op| check_txt.contains(&format!("Op_{op}")))
        .cloned()
        .collect();
    assert_eq!(
        found_ops.len(),
        win_list.len(),
        "every acknowledged winning CAS op must persist"
    );
    assert!(!check_txt.contains("should_fail_428"));
}

// 覆盖:§causal-execution#RENA-CE-L2-01 MA-B03 (T-05, T-13)
#[tokio::test]
async fn ma_b03_oracle_free_two_world_indistinguishability() {
    let dir1 = TempDir::new().unwrap();
    let dir2 = TempDir::new().unwrap();
    let auth_args = vec![
        "--auth".into(),
        "admin:pw".into(),
        "--auth".into(),
        "other:pw".into(),
        "--auth-principal".into(),
        "admin=system_admin:admin".into(),
        "--auth-principal".into(),
        "other=autonomous_agent:agent".into(),
        "--auth-markings".into(),
        "other=allow=DEPT_PUBLIC".into(),
    ];
    let (_g1, base1) = spawn_disk_rena(dir1.path(), &auth_args).await;
    let (_g2, base2) = spawn_disk_rena(dir2.path(), &auth_args).await;
    let c = http_client();

    for (base, with_secret) in [(&base1, true), (&base2, false)] {
        let r = c
            .put(format!("{base}/v1/api/lo/v1/datasets/default/schema"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "payload": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/ma#> .\nex:Unit <http://www.w3.org/2000/01/rdf-schema#subClassOf> rmeta:Perspective .",
                "format": "turtle",
                "authority_mode": "rena"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let mk = c
            .put(format!("{base}/v1/api/lo/v1/datasets/default/admin/markings"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "marking_policy_enabled": true,
                "rules": [
                    { "target": { "kind": "named_graph", "graph_iri": "urn:secret:plan_x" }, "required_markings": ["DEPT_SECRET"], "denied_markings": [] },
                    { "target": { "kind": "entity", "entity_iri": "https://example.org/ma#PlanX" }, "required_markings": ["DEPT_SECRET"], "denied_markings": [] }
                ]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(mk.status(), StatusCode::OK);
        let body = if with_secret {
            "PREFIX ex: <https://example.org/ma#> INSERT DATA { ex:Public ex:v 1 . ex:PlanX ex:v 999 . GRAPH <urn:secret:plan_x> { ex:PlanX ex:classified \"yes\" . } }"
        } else {
            "PREFIX ex: <https://example.org/ma#> INSERT DATA { ex:Public ex:v 1 . }"
        };
        let u = c
            .post(format!("{base}/dataset/default/update"))
            .basic_auth("admin", Some("pw"))
            .header("Content-Type", "application/sparql-update")
            .body(body)
            .send()
            .await
            .unwrap();
        assert!(u.status().is_success());
    }

    // Identical probe requests from unauthorized `other` must yield byte-identical status and response body across W1 and W2.
    let probes = [
        ("GET", "/dataset/default/sparql?query=SELECT%20%3Fs%20%3Fp%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D", Value::Null),
        ("GET", "/dataset/default/sparql?query=ASK%20%7B%20%3Chttps%3A%2F%2Fexample.org%2Fma%23PlanX%3E%20%3Fp%20%3Fo%20%7D", Value::Null),
        ("GET", "/dataset/default/data?graph=urn%3Asecret%3Aplan_x", Value::Null),
        ("GET", "/v1/api/lo/v1/datasets/default/refs/canonical/sparql?query=SELECT%20(COUNT(*)%20AS%20%3Fc)%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D", Value::Null),
        ("POST", "/v1/api/lo/v1/datasets/default/awaken", json!({ "focus": ["https://example.org/ma#PlanX"], "cursor": 1 })),
        ("POST", "/v1/api/lo/v1/datasets/default/awaken", json!({ "focus": ["https://example.org/ma#Public"], "caller_scope_actor": "https://example.org/ma#Public", "cursor": 1 })),
        ("POST", "/v1/api/lo/v1/datasets/default/bottleneck", json!({ "goal_expr": "https://example.org/ma#PlanX.https://example.org/ma#v >= 1000" })),
    ];

    for (method, path, payload) in probes {
        let req1 = if method == "GET" {
            c.get(format!("{base1}{path}"))
        } else {
            c.post(format!("{base1}{path}")).json(&payload)
        };
        let req2 = if method == "GET" {
            c.get(format!("{base2}{path}"))
        } else {
            c.post(format!("{base2}{path}")).json(&payload)
        };
        let r1 = req1.basic_auth("other", Some("pw")).send().await.unwrap();
        let r2 = req2.basic_auth("other", Some("pw")).send().await.unwrap();
        let s1 = r1.status();
        let s2 = r2.status();
        let b1 = r1.text().await.unwrap();
        let b2 = r2.text().await.unwrap();
        assert_eq!(
            s1, s2,
            "oracle status leak on {method} {path}: {s1} vs {s2}"
        );
        // Strip only non-semantic packet_id / timestamps if JSON contains dynamic identifiers.
        assert_eq!(
            b1, b2,
            "oracle body leak on {method} {path}:\nW1={b1}\nW2={b2}"
        );
    }
}

// 覆盖:§causal-execution#RENA-CE-L2-02,07 MA-B04 (T-13)
#[tokio::test]
async fn ma_b04_cold_restart_and_fresh_disk_replay_byte_identical() {
    let dir_a = TempDir::new().unwrap();
    let dir_b = TempDir::new().unwrap();
    let auth_args = vec![
        "--auth".into(),
        "admin:pw".into(),
        "--auth-principal".into(),
        "admin=system_admin:admin".into(),
    ];

    async fn run_replay_seq(c: &Client, base: &str) -> (String, String, Value, String) {
        let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex:    <https://example.org/replay#> .
ex:Wh a rdfs:Class .
ex:stock a rdfs:Property .
ex:RS a rmeta:RuleSet ; rmeta:prologue "PREFIX ex: <https://example.org/replay#>" .
ex:R1 a rmeta:Rule ; rmeta:inRuleSet ex:RS ; rmeta:validFrom 0 ; rmeta:srl "RULE { ?s ex:arr ?x } WHERE { ?s ex:nom ?x }" .
"#;
        let r = c
            .put(format!("{base}/v1/api/lo/v1/datasets/default/schema"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        let fork = c
            .post(format!(
                "{base}/v1/api/lo/v1/datasets/default/refs/canonical:fork"
            ))
            .basic_auth("admin", Some("pw"))
            .json(&json!({ "kind": "branch", "name": "replay-br", "persistent": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(fork.status(), StatusCode::OK);
        let etag0 = fork
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        // Deterministic commit step 1.
        let cm = c
            .post(format!("{base}/v1/api/lo/v1/datasets/default/commit"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "ref": { "kind": "branch", "name": "replay-br" },
                "cas": { "head_digest": etag0.trim_matches('"') },
                "adds": [
                    { "s": { "kind": "iri", "value": "https://example.org/replay#W1" }, "p": "https://example.org/replay#stock", "o": { "kind": "literal", "lexical": "100.0", "datatype": "http://www.w3.org/2001/XMLSchema#double" } },
                    { "s": { "kind": "iri", "value": "https://example.org/replay#W1" }, "p": "https://example.org/replay#nom", "o": { "kind": "literal", "lexical": "48", "datatype": "http://www.w3.org/2001/XMLSchema#integer" } }
                ]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(cm.status(), StatusCode::OK);
        let etag1 = cm
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        // Deterministic hybrid evolve step 2.
        let ev = c
            .post(format!("{base}/v1/api/lo/v1/datasets/default/evolve"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "ref": { "kind": "branch", "name": "replay-br" },
                "cas": { "head_digest": etag1.trim_matches('"') },
                "schedule_events": [
                    {
                        "event_id": "e_add",
                        "due_sim_time": 1.0,
                        "priority": 10,
                        "payload": { "op": "adjust_scalar_stock", "entity_iri": "https://example.org/replay#W1", "property_iri": "https://example.org/replay#stock", "delta": 25.0 }
                    },
                    {
                        "event_id": "e_sub",
                        "due_sim_time": 1.0,
                        "priority": 5,
                        "payload": { "op": "adjust_scalar_stock", "entity_iri": "https://example.org/replay#W1", "property_iri": "https://example.org/replay#stock", "delta": -10.0 }
                    }
                ],
                "horizon": {
                    "advance_sim_time": 2.0,
                    "max_ticks": 16,
                    "comm_dt": 1.0,
                    "ode_solver_id": "rena.solver.discrete_event.v1",
                    "integration_dt": 0.1,
                    "root_tol": 1e-9,
                    "max_substeps": 1000,
                    "max_hybrid_hops": 16,
                    "tie_break": "priority_then_lexical"
                },
                "dry_run": false,
                "idempotency_key": "replay-ev-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            ev.status(),
            StatusCode::OK,
            "evolve: {}",
            ev.text().await.unwrap()
        );

        // Ledger receipt step 3.
        let lr = c
            .post(format!(
                "{base}/v1/api/lo/v1/datasets/default/ledger/receipts"
            ))
            .basic_auth("admin", Some("pw"))
            .header("If-Match", "\"ledger:0\"")
            .json(&json!({
                "receipt": {
                    "receipt_id": "rcp_replay_1",
                    "target_subject_iri": "https://example.org/replay#W1",
                    "expectation": {
                        "expectation_kind": "numeric_band_micros",
                        "predicate_iri": "https://example.org/replay#arr",
                        "target_micros": 48,
                        "tolerance_micros": 1,
                        "unit_iri": "u:kg"
                    },
                    "due_at_cursor": 2,
                    "recorded_at_cursor": 1
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            lr.status(),
            StatusCode::CREATED,
            "receipt: {}",
            lr.text().await.unwrap()
        );

        capture_digests(c, base).await
    }

    async fn capture_digests(c: &Client, base: &str) -> (String, String, Value, String) {
        let exp = c
            .get(format!(
                "{base}/dataset/default/export?profile=rena-physical-dataset/2"
            ))
            .basic_auth("admin", Some("pw"))
            .header("Accept", "application/json")
            .send()
            .await
            .unwrap();
        assert_eq!(exp.status(), StatusCode::OK, "export: {}", exp.status());
        let exp_json: Value = exp.json().await.unwrap();
        let raw_nq = exp_json["nquads"]
            .as_str()
            .expect("export nquads")
            .to_string();
        let nq_exact = canonical_nquads_digest(&raw_nq, false);
        let nq_det = canonical_nquads_digest(&raw_nq, true);

        let rinfo = c
            .get(format!(
                "{base}/v1/api/lo/v1/datasets/default/refs/replay-br"
            ))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        assert_eq!(rinfo.status(), StatusCode::OK);
        let rjson: Value = rinfo.json().await.unwrap();

        let led = c
            .get(format!("{base}/v1/api/lo/v1/datasets/default/ledger"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap();
        assert_eq!(led.status(), StatusCode::OK);
        let led_digest = sha256_str(&led.text().await.unwrap());
        (nq_exact, nq_det, rjson, led_digest)
    }

    let c = http_client();
    let (guard_a, base_a) = spawn_disk_rena(dir_a.path(), &auth_args).await;
    let (nq_a1_exact, nq_a1_det, ref_a1, led_a1) = run_replay_seq(&c, &base_a).await;
    guard_a.crash();

    // Cold restart DiskDataset A on the exact same directory.
    let (_guard_a2, base_a2) = spawn_disk_rena(dir_a.path(), &auth_args).await;
    let (nq_a2_exact, nq_a2_det, ref_a2, led_a2) = capture_digests(&c, &base_a2).await;

    // Fresh DiskDataset B replaying the exact same sequence.
    let (_guard_b, base_b) = spawn_disk_rena(dir_b.path(), &auth_args).await;
    let (_nq_b_exact, nq_b_det, ref_b, led_b) = run_replay_seq(&c, &base_b).await;

    assert_eq!(
        nq_a1_exact, nq_a2_exact,
        "cold restart exact N-Quads digest mismatch"
    );
    assert_eq!(
        nq_a1_det, nq_a2_det,
        "cold restart deterministic N-Quads digest mismatch"
    );
    assert_eq!(ref_a1["etag"], ref_a2["etag"], "cold restart etag mismatch");
    assert_eq!(
        ref_a1["base_state_generation"], ref_a2["base_state_generation"],
        "cold restart base_state_generation mismatch"
    );
    assert_eq!(led_a1, led_a2, "cold restart ledger digest mismatch");
    assert_eq!(
        nq_a1_det, nq_b_det,
        "fresh replay deterministic N-Quads digest must be byte-identical"
    );
    assert_eq!(ref_a1["etag"], ref_b["etag"], "fresh replay etag mismatch");
    assert_eq!(
        ref_a1["base_state_generation"], ref_b["base_state_generation"],
        "fresh replay base_state_generation mismatch"
    );
    assert_eq!(
        led_a1, led_b,
        "fresh replay ledger digest must be byte-identical"
    );
}
