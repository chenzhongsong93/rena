// 覆盖:§causal-execution#RENA-CE-L2-01..07 & §system-dynamics#RENA-SD-LO-02 E2E-BENCH-A (T-12)
//! Benchmark A: 领域无关商业运营 / 供应链多仓反事实沙盘 `subprocess black-box` 端到端验收。
//! 覆盖 `SC-A01..SC-A05`：4 条并行 What-If 分支 + 嵌套派生 + 并发正典隔离 + `delay3`/`Rk45` 混合演化 +
//! 帕累托零违规入选 + `causal/v1` 多世界 `b1` 隔离 + 同刻乱序决胜确定性 + MUS/Dominator Cut 与探索沙盒 +
//! 冷重启残差与非回溯 `Epoch N+1` 演进 + 跨入口 RLS / 非白名单 Fuseki 硬拒 / `SystemAdmin` 显式 `Deny`。

use reqwest::{header, Client, StatusCode};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;

fn ensure_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind free loopback port")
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

fn sc_auth_args() -> Vec<String> {
    vec![
        "--auth".into(),
        "admin:pw".into(),
        "--auth".into(),
        "admin_deny:pw".into(),
        "--auth".into(),
        "east:pw".into(),
        "--auth".into(),
        "south:pw".into(),
        "--auth".into(),
        "agent_east:pw".into(),
        "--auth-principal".into(),
        "admin=system_admin:admin".into(),
        "--auth-principal".into(),
        "admin_deny=system_admin:admin".into(),
        "--auth-principal".into(),
        "east=human_author:author".into(),
        "--auth-principal".into(),
        "south=human_author:author".into(),
        "--auth-principal".into(),
        "agent_east=autonomous_agent:agent".into(),
        "--auth-markings".into(),
        "admin_deny=deny=DENY_FLOOR_PRICE".into(),
        "--auth-markings".into(),
        "east=allow=DEPT_EAST".into(),
        "--auth-markings".into(),
        "south=allow=DEPT_SOUTH".into(),
        "--auth-markings".into(),
        "agent_east=allow=DEPT_EAST".into(),
    ]
}

async fn spawn_disk_sc(dir: &Path) -> (ChildGuard, String) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let mut args = vec![
        "serve".to_string(),
        "--storage".into(),
        "disk".into(),
        "--dir".into(),
        dir.to_str().expect("utf8 dir").to_string(),
        "--port".into(),
        port.to_string(),
    ];
    args.extend(sc_auth_args());
    let child = Command::new(bin)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rena serve --storage disk");
    let mut guard = ChildGuard(Some(child));
    let base = format!("http://127.0.0.1:{port}");
    let c = http_client();
    for _ in 0..180 {
        if let Ok(Some(st)) = guard.0.as_mut().unwrap().try_wait() {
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
    panic!("rena health timeout on {base}");
}

fn turtle_str_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn read_pack(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/build-with-packs")
        .join(name)
        .pipe(|p| std::fs::read_to_string(p).expect("read build-with pack"))
}

trait PipeExt: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> PipeExt for T {}

fn supply_chain_schema_ttl() -> String {
    let mech = json!({
        "contract": "rena-world-mechanisms/1",
        "benchmark_id": "supply-chain-bench-a",
        "dimensions": {
            "base": ["kg", "day"],
            "conversions": [],
            "property_units": { "https://example.org/sc#inventoryStock": "kg" }
        },
        "clock": { "time_unit": "day", "integration_dt": 0.1, "horizon_days": 8.0 },
        "flow_templates": [{
            "id": "delayed_replenish",
            "description": "3rd-order Erlang delayed cross-hub replenishment",
            "match": { "entity_type": "https://example.org/sc#Warehouse", "var": "w" },
            "inflow": { "target": "w", "stock": "https://example.org/sc#inventoryStock" },
            "rate_expression": "delay3(10.0[kg/day], 3.0, 0.0[kg/day])",
            "rate_unit": "kg/day"
        }],
        "threshold_rules": [],
        "action_schemas": [],
        "stock_boundaries": [{
            "entity_type": "https://example.org/sc#Warehouse",
            "stock": "https://example.org/sc#inventoryStock",
            "min": 0.0,
            "max": 10000.0,
            "kind": "strict_invariant"
        }],
        "anchors": []
    });
    let oblig = read_pack("obligation-sla.ttl");
    format!(
        r#"
{oblig}
@prefix lo-sys: <urn:rena:lo:sys#> .
@prefix sc:     <https://example.org/sc#> .

sc:OpsUnit rdfs:subClassOf rmeta:Perspective .
sc:sharedHub rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain rmeta:Perspective .
sc:Warehouse a owl:Class .
sc:inventoryStock a rdfs:Property .
sc:floorPrice a rdfs:Property .
sc:nominalArrival a rdfs:Property .
sc:congestedArrival a rdfs:Property .
sc:arrivalMicros a rdfs:Property .
sc:stockAlert rdfs:subPropertyOf rmeta:signal ; rmeta:salience "0.8"^^xsd:decimal .

<urn:rena:lo:mech> lo-sys:mechanismsJson "{}" .

sc:StockNonNegativeShape a sh:NodeShape ;
    rmeta:validFrom 0 ;
    sh:targetClass sc:Warehouse ;
    sh:property [
        sh:path sc:inventoryStock ;
        sh:minInclusive 0 ;
        sh:severity sh:Violation ;
        sh:message "warehouse stock must be non-negative"
    ] .

sc:ScRules a rmeta:RuleSet ;
    rmeta:prologue "PREFIX sc: <https://example.org/sc#>\n" .

sc:RuleArrivalV1 a rmeta:Rule ;
    rmeta:inRuleSet sc:ScRules ;
    rmeta:validFrom 0 ;
    rmeta:srl "RULE {{ ?s sc:arrivalMicros ?x }} WHERE {{ ?s sc:nominalArrival ?x }}" .
"#,
        turtle_str_escape(&mech.to_string())
    )
}

async fn seed_sc_world(c: &Client, base: &str) {
    let r = c
        .put(format!("{base}/v1/api/lo/v1/datasets/default/schema"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "payload": supply_chain_schema_ttl(),
            "format": "turtle",
            "authority_mode": "rena"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "schema: {}",
        r.text().await.unwrap()
    );

    let can = c
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical"
        ))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    let can_etag = can
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let upd = r#"
PREFIX sc: <https://example.org/sc#>
INSERT DATA {
    sc:EastOps a sc:OpsUnit ; sc:sharedHub sc:CarrierHubShared .
    sc:SouthOps a sc:OpsUnit ; sc:sharedHub sc:CarrierHubShared .
    sc:HubCentral a sc:Warehouse ; sc:inventoryStock 500.0 .
    sc:WhEast a sc:Warehouse ; sc:inventoryStock 100.0 ; sc:floorPrice 98.5 .
    sc:WhSouth a sc:Warehouse ; sc:inventoryStock 250.0 ; sc:floorPrice 88.0 .
}
"#;
    let r = c
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical/sparql"
        ))
        .basic_auth("admin", Some("pw"))
        .header("If-Match", &can_etag)
        .json(&json!({ "update": upd }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "seed: {}",
        r.text().await.unwrap()
    );
}

fn parse_mcp_json_or_sse(raw: &str) -> Value {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return v;
    }
    for line in raw.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                return v;
            }
        }
    }
    panic!("cannot parse MCP response: {raw}");
}

async fn call_mcp_with_auth(
    c: &Client,
    base: &str,
    user: &str,
    pw: &str,
    tool: &str,
    args: Value,
) -> Value {
    let url = format!("{base}/mcp");
    let init = c
        .post(&url)
        .basic_auth(user, Some(pw))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "bench-a", "version": "0.1" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    let sid = init
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let _ = c
        .post(&url)
        .basic_auth(user, Some(pw))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();
    let call = c
        .post(&url)
        .basic_auth(user, Some(pw))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(call.status(), StatusCode::OK);
    let outer = parse_mcp_json_or_sse(&call.text().await.unwrap());
    let text = outer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("unexpected MCP payload: {outer}"));
    serde_json::from_str(text).expect("parse MCP tool JSON")
}

// 覆盖:§causal-execution#RENA-CE-L2-02 & §system-dynamics#RENA-SD-LO-02 SC-A01 (T-03, T-04, T-12)
#[tokio::test]
async fn sc_a01_four_whatif_branches_hybrid_delay3_isolation_pareto_and_causal_v1() {
    let dir = TempDir::new().unwrap();
    let (_g, base) = spawn_disk_sc(dir.path()).await;
    let c = http_client();
    seed_sc_world(&c, &base).await;

    // 1. Fork 4 What-If branches (incl. br4 forked from br1 = nested parent_branch).
    // `fork_ref` pins the base snapshot by default so concurrent canonical writes stay isolated.
    let mut etags = std::collections::BTreeMap::new();
    for (name, base_ref) in [
        ("br1", "canonical"),
        ("br2", "canonical"),
        ("br3", "canonical"),
        ("br4", "br1"),
    ] {
        let f = c
            .post(format!(
                "{base}/v1/api/lo/v1/datasets/default/refs/{base_ref}:fork"
            ))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "kind": "branch",
                "name": name,
                "persistent": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            f.status(),
            StatusCode::OK,
            "fork {name}: {}",
            f.text().await.unwrap()
        );
        etags.insert(
            name.to_string(),
            f.headers()
                .get("etag")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
        );
    }

    // 2. Concurrent canonical write 500.0 -> 520.0 MUST NOT leak into isolated active branches.
    let can = c
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical"
        ))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    let can_etag = can
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let mut_can = c
        .post(format!("{base}/v1/api/lo/v1/datasets/default/refs/canonical/sparql"))
        .basic_auth("admin", Some("pw"))
        .header("If-Match", &can_etag)
        .json(&json!({
            "update": "PREFIX sc: <https://example.org/sc#> DELETE DATA { sc:HubCentral sc:inventoryStock 500.0 } ; INSERT DATA { sc:HubCentral sc:inventoryStock 520.0 }"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        mut_can.status(),
        StatusCode::OK,
        "can update: {}",
        mut_can.text().await.unwrap()
    );

    // 3. Evolve all 4 branches with Rk45 + delay3; br1 cancels ord_1 (+50 at t=1.5) at t=1.0, br2 keeps ord_1.
    let mut final_stocks = std::collections::BTreeMap::new();
    for name in ["br1", "br2", "br3", "br4"] {
        let mut events = vec![json!({
            "event_id": "ord_1",
            "due_sim_time": 1.5,
            "priority": 10,
            "payload": {
                "op": "adjust_scalar_stock",
                "entity_iri": "https://example.org/sc#HubCentral",
                "property_iri": "https://example.org/sc#inventoryStock",
                "delta": 50.0,
                "unit": "kg"
            }
        })];
        if name == "br1" || name == "br4" {
            events.push(json!({
                "event_id": "cancel_ord_1",
                "due_sim_time": 1.0,
                "priority": 100,
                "payload": {
                    "op": "cancel_scheduled_event",
                    "target_event_id": "ord_1",
                    "reason": "port_disruption"
                }
            }));
        }
        let resp = c
            .post(format!("{base}/v1/api/lo/v1/datasets/default/evolve"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "ref": { "kind": "branch", "name": name },
                "cas": { "head_digest": etags[name].trim_matches('"') },
                "schedule_events": events,
                "horizon": {
                    "advance_sim_time": 2.0,
                    "max_ticks": 16,
                    "comm_dt": 1.0,
                    "ode_solver_id": "rena.solver.ode_rk45.v1",
                    "integration_dt": 0.1,
                    "root_tol": 1e-9,
                    "max_substeps": 5000,
                    "max_hybrid_hops": 32,
                    "tie_break": "priority_then_lexical"
                },
                "dry_run": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "evolve {name}: {}",
            resp.text().await.unwrap()
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["committed"], true);
        let hub_key = "https://example.org/sc#HubCentral|https://example.org/sc#inventoryStock";
        let hub_stock = body["tracked_stocks_final"][hub_key]
            .as_f64()
            .expect("hub stock");
        if name == "br1" || name == "br4" {
            assert!(
                body["segments"].as_array().unwrap().iter().any(|s| {
                    s["cancelled_event_ids"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v == "ord_1")
                }),
                "{name} must cancel ord_1"
            );
        }
        final_stocks.insert(name.to_string(), hub_stock);
    }
    // Exact difference between br2 (ord_1 applied) and br1/br4 (ord_1 cancelled) MUST equal 50.0 (< 1e-6),
    // proving cancelled arrival = 0 and mass conservation across identical ODE paths.
    let diff = (final_stocks["br2"] - final_stocks["br1"]).abs();
    assert!(
        (diff - 50.0).abs() < 1e-6,
        "cancelled arrival / mass conservation drift: {final_stocks:?}"
    );
    assert!(
        (final_stocks["br1"] - final_stocks["br4"]).abs() < 1e-6,
        "nested branch br4 must match br1: {final_stocks:?}"
    );
    // Isolated base check: canonical bump +20 must NOT appear in br1/br2 (500 + delay3 < 520).
    assert!(
        final_stocks["br1"] < 520.0,
        "canonical 500->520 leaked into isolated branch br1: {}",
        final_stocks["br1"]
    );

    // 4. Pareto ripple excludes SHACL-violating candidate (stock < 0).
    let rip = c
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "ref": "canonical",
            "focus": ["https://example.org/sc#EastOps"],
            "cursor": 1,
            "candidates": [
                {
                    "id": "cand_bad_neg",
                    "adds": [{
                        "s": { "kind": "iri", "value": "https://example.org/sc#WhEast" },
                        "p": "https://example.org/sc#inventoryStock",
                        "o": { "kind": "literal", "lexical": "-25", "datatype": "http://www.w3.org/2001/XMLSchema#integer" }
                    }],
                    "deletes": [{
                        "s": { "kind": "iri", "value": "https://example.org/sc#WhEast" },
                        "p": "https://example.org/sc#inventoryStock",
                        "o": { "kind": "literal", "lexical": "100.0", "datatype": "http://www.w3.org/2001/XMLSchema#double" }
                    }]
                },
                {
                    "id": "cand_ok",
                    "adds": [{
                        "s": { "kind": "iri", "value": "https://example.org/sc#EastOps" },
                        "p": "https://example.org/sc#stockAlert",
                        "o": { "kind": "literal", "lexical": "watch" }
                    }],
                    "deletes": []
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        rip.status(),
        StatusCode::OK,
        "ripple: {}",
        rip.text().await.unwrap()
    );
    let rj: Value = rip.json().await.unwrap();
    let frontier = rj["pareto_frontier"].as_array().unwrap();
    assert!(
        !frontier.iter().any(|v| v == "cand_bad_neg"),
        "hard-violating candidate must never enter pareto_frontier: {rj}"
    );
    assert!(rj["excluded_infeasible_ids"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "cand_bad_neg"));

    // 5. causal/v1 thin delegation: two worlds with same branch name `b1` stay isolated + emit RFC 8594 headers.
    #[cfg(feature = "legacy-causal")]
    {
        for w in ["world_1", "world_2"] {
            let cr = c
                .post(format!("{base}/v1/api/causal/v1/datasets/default/branches"))
                .basic_auth("admin", Some("pw"))
                .json(&json!({ "world_id": w, "branch": "b1", "delegate_lo_evolve": true }))
                .send()
                .await
                .unwrap();
            assert!(cr.status().is_success(), "causal init {w}: {}", cr.status());
            assert_eq!(
                cr.headers()
                    .get("deprecation")
                    .and_then(|v| v.to_str().ok()),
                Some("true")
            );
            assert_eq!(
                cr.headers().get("sunset").and_then(|v| v.to_str().ok()),
                Some("v0.13.0")
            );
        }
        let refs: Value = c
            .get(format!("{base}/v1/api/lo/v1/datasets/default/refs"))
            .basic_auth("admin", Some("pw"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ref_names: Vec<String> = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["reference"]["name"].as_str().map(String::from))
            .collect();
        assert!(ref_names.iter().any(|n| n.contains("world_1")));
        assert!(ref_names.iter().any(|n| n.contains("world_2")));
    }
}

// 覆盖:§causal-execution#RENA-CE-L2-02 SC-A02 (T-03, T-12)
#[tokio::test]
async fn sc_a02_same_timestamp_event_shuffle_determinism() {
    let dir = TempDir::new().unwrap();
    let (_g, base) = spawn_disk_sc(dir.path()).await;
    let c = http_client();
    seed_sc_world(&c, &base).await;

    let ev_cancel = json!({
        "event_id": "01_cancel_ord7",
        "due_sim_time": 4.0,
        "priority": 100,
        "payload": { "op": "cancel_scheduled_event", "target_event_id": "ord_7", "reason": "disruption" }
    });
    let ev_guard = json!({
        "event_id": "02_guard_note",
        "due_sim_time": 4.0,
        "priority": 80,
        "payload": {
            "op": "set_property",
            "entity_iri": "https://example.org/sc#WhEast",
            "property_iri": "https://example.org/sc#guardStatus",
            "value": { "kind": "literal", "lexical": "checked" }
        }
    });
    let ev_deduct = json!({
        "event_id": "03_deduct_30",
        "due_sim_time": 4.0,
        "priority": 50,
        "payload": {
            "op": "adjust_scalar_stock",
            "entity_iri": "https://example.org/sc#WhEast",
            "property_iri": "https://example.org/sc#inventoryStock",
            "delta": -30.0,
            "unit": "kg"
        }
    });
    let ev_arr = json!({
        "event_id": "ord_7",
        "due_sim_time": 4.0,
        "priority": 10,
        "payload": {
            "op": "adjust_scalar_stock",
            "entity_iri": "https://example.org/sc#WhEast",
            "property_iri": "https://example.org/sc#inventoryStock",
            "delta": 50.0,
            "unit": "kg"
        }
    });

    let perms = vec![
        vec![
            ev_cancel.clone(),
            ev_guard.clone(),
            ev_deduct.clone(),
            ev_arr.clone(),
        ],
        vec![
            ev_arr.clone(),
            ev_deduct.clone(),
            ev_guard.clone(),
            ev_cancel.clone(),
        ],
        vec![
            ev_deduct.clone(),
            ev_arr.clone(),
            ev_cancel.clone(),
            ev_guard.clone(),
        ],
    ];
    let key = "https://example.org/sc#WhEast|https://example.org/sc#inventoryStock";
    let mut reference_bits: Option<u64> = None;
    for (idx, events) in perms.into_iter().enumerate() {
        let resp = c
            .post(format!("{base}/v1/api/lo/v1/datasets/default/evolve"))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "ref": "canonical",
                "schedule_events": events,
                "horizon": {
                    "advance_sim_time": 4.0,
                    "max_ticks": 16,
                    "comm_dt": 4.0,
                    "ode_solver_id": "rena.solver.discrete_event.v1",
                    "integration_dt": 0.1,
                    "root_tol": 1e-9,
                    "max_substeps": 1000,
                    "max_hybrid_hops": 16,
                    "tie_break": "priority_then_lexical"
                },
                "dry_run": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "perm {idx}: {}",
            resp.text().await.unwrap()
        );
        let body: Value = resp.json().await.unwrap();
        let stock = body["tracked_stocks_final"][key].as_f64().unwrap();
        assert!(
            (stock - 70.0).abs() < 1e-9,
            "perm {idx}: expected 100 - 30 = 70 (ord_7 cancelled), got {stock}"
        );
        let bits = stock.to_bits();
        if let Some(ref_b) = reference_bits {
            assert_eq!(bits, ref_b, "perm {idx} f64::to_bits() diverged");
        } else {
            reference_bits = Some(bits);
        }
    }
}

// 覆盖:§causal-execution#RENA-CE-L2-03,04 SC-A03 (T-06, T-07, T-12)
#[tokio::test]
async fn sc_a03_bottleneck_mus_dominator_cut_and_explorer_simulate() {
    let dir = TempDir::new().unwrap();
    let (_g, base) = spawn_disk_sc(dir.path()).await;
    let c = http_client();
    seed_sc_world(&c, &base).await;

    let bn = c
        .post(format!("{base}/v1/api/lo/v1/datasets/default/bottleneck"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "ref": "canonical",
            "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 200",
            "candidate_constraints": [
                { "constraint_id": "lead_time_min_5d", "entity_iri": "https://example.org/sc#WhEast", "property_iri": "https://example.org/sc#leadTime", "bound_expr": ">= 5", "rigidity": "relaxable_transition_mechanism" },
                { "constraint_id": "single_supplier_cap", "entity_iri": "https://example.org/sc#WhEast", "property_iri": "https://example.org/sc#supplierCap", "bound_expr": "<= 40", "rigidity": "relaxable_transition_mechanism" },
                { "constraint_id": "no_transshipment", "entity_iri": "https://example.org/sc#WhEast", "property_iri": "https://example.org/sc#transship", "bound_expr": "== false", "rigidity": "relaxable_transition_mechanism" }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bn.status(),
        StatusCode::OK,
        "bottleneck: {}",
        bn.text().await.unwrap()
    );
    let bnj: Value = bn.json().await.unwrap();
    assert_eq!(bnj["protocol"], "rena-explorer/1");
    assert_eq!(
        bnj["scope_bound"]["certified_infinite_horizon_unreachable"],
        false
    );
    assert!(!bnj["minimal_cut_atoms"].as_array().unwrap().is_empty());

    // Valid sandbox explorer proposal -> canonical_or_branch_mutated == false.
    let sim = c
        .post(format!("{base}/v1/api/lo/v1/datasets/default/explorer:simulate"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "protocol": "rena-explorer/1",
            "proposal_id": "sc_transship_d1",
            "source_packet_id": bnj["packet_id"],
            "target_ref": { "kind": "canonical" },
            "base_cursor": 0,
            "base_epoch": 1,
            "change_slot": "D1",
            "adds": [{
                "s": { "kind": "iri", "value": "https://example.org/sc#WhEast" },
                "p": "https://example.org/sc#inventoryStock",
                "o": { "kind": "literal", "lexical": "220.0", "datatype": "http://www.w3.org/2001/XMLSchema#double" }
            }],
            "deletes": [{
                "s": { "kind": "iri", "value": "https://example.org/sc#WhEast" },
                "p": "https://example.org/sc#inventoryStock",
                "o": { "kind": "literal", "lexical": "100.0", "datatype": "http://www.w3.org/2001/XMLSchema#double" }
            }],
            "distinguishing_expectations": ["east_stock_reaches_220"],
            "effective_cursor": 0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        sim.status(),
        StatusCode::OK,
        "simulate: {}",
        sim.text().await.unwrap()
    );
    let simj: Value = sim.json().await.unwrap();
    assert_eq!(simj["canonical_or_branch_mutated"], false);

    // Self-licensing attack attempting to touch rmeta:worldTruth -> rejected 422.
    let bad = c
        .post(format!("{base}/v1/api/lo/v1/datasets/default/explorer:simulate"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "protocol": "rena-explorer/1",
            "proposal_id": "sc_attack",
            "target_ref": { "kind": "canonical" },
            "base_cursor": 0,
            "base_epoch": 1,
            "change_slot": "D2_trans",
            "candidate_schema_patch_trig": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/sc#> .\n<https://rena.xingdongweitu.com/meta#worldTruth> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> ex:p .",
            "distinguishing_expectations": ["x"],
            "effective_cursor": 0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

// 覆盖:§causal-execution#RENA-CE-L2-05,06 SC-A04 (T-08, T-09, T-12)
#[tokio::test]
async fn sc_a04_residual_cold_restart_and_non_retroactive_epoch_evolution() {
    let dir = TempDir::new().unwrap();
    let (guard1, base1) = spawn_disk_sc(dir.path()).await;
    let c = http_client();
    seed_sc_world(&c, &base1).await;

    // Seed facts for OP2 counterfactual holdout validation.
    let adds = vec![
        ("https://example.org/sc#T0", "1", "31"),
        ("https://example.org/sc#H1", "2", "31"),
        ("https://example.org/sc#H2", "2", "31"),
    ]
    .into_iter()
    .flat_map(|(s, cur, cong)| {
        vec![
            json!({ "s": { "kind": "iri", "value": s }, "p": "https://rena.xingdongweitu.com/meta#cursor", "o": { "kind": "literal", "lexical": cur, "datatype": "http://www.w3.org/2001/XMLSchema#nonNegativeInteger" } }),
            json!({ "s": { "kind": "iri", "value": s }, "p": "https://example.org/sc#nominalArrival", "o": { "kind": "literal", "lexical": "48", "datatype": "http://www.w3.org/2001/XMLSchema#integer" } }),
            json!({ "s": { "kind": "iri", "value": s }, "p": "https://example.org/sc#congestedArrival", "o": { "kind": "literal", "lexical": cong, "datatype": "http://www.w3.org/2001/XMLSchema#integer" } }),
        ]
    })
    .collect::<Vec<_>>();
    let can_ref = c
        .get(format!(
            "{base1}/v1/api/lo/v1/datasets/default/refs/canonical"
        ))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap();
    let can_etag = can_ref
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cm = c
        .post(format!("{base1}/v1/api/lo/v1/datasets/default/commit"))
        .basic_auth("admin", Some("pw"))
        .header("If-Match", &can_etag)
        .json(&json!({ "ref": "canonical", "adds": adds }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cm.status(),
        StatusCode::OK,
        "seed facts: {}",
        cm.text().await.unwrap()
    );

    // Record receipts (expected 48 -> observe 31 residual).
    let mut g = 0u64;
    for (rid, subj) in [
        ("r_train", "https://example.org/sc#T0"),
        ("r_h1", "https://example.org/sc#H1"),
        ("r_h2", "https://example.org/sc#H2"),
    ] {
        let rr = c
            .post(format!(
                "{base1}/v1/api/lo/v1/datasets/default/ledger/receipts"
            ))
            .basic_auth("admin", Some("pw"))
            .header("If-Match", format!("\"ledger:{g}\""))
            .json(&json!({
                "receipt": {
                    "receipt_id": rid,
                    "target_subject_iri": subj,
                    "expectation": {
                        "expectation_kind": "numeric_band_micros",
                        "predicate_iri": "https://example.org/sc#arrivalMicros",
                        "target_micros": 48,
                        "tolerance_micros": 1,
                        "unit_iri": "u:kg"
                    },
                    "due_at_cursor": 2,
                    "recorded_at_cursor": 2,
                    "closure_complete": true
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            rr.status(),
            StatusCode::CREATED,
            "receipt {rid}: {}",
            rr.text().await.unwrap()
        );
        g = rr.json::<Value>().await.unwrap()["ledger_generation"]
            .as_u64()
            .unwrap();
    }

    let mut train_res_id = String::new();
    for rid in ["r_train", "r_h1", "r_h2"] {
        let rc = c
            .post(format!(
                "{base1}/v1/api/lo/v1/datasets/default/ledger:reconcile"
            ))
            .basic_auth("admin", Some("pw"))
            .json(&json!({
                "receipt_id": rid,
                "cas_ledger_generation": g,
                "observed_at_cursor": 2,
                "observed_value_micros": 31,
                "unit_iri": "u:kg",
                "note": "congestion_residual_48_to_31"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            rc.status(),
            StatusCode::OK,
            "reconcile {rid}: {}",
            rc.text().await.unwrap()
        );
        let rcj: Value = rc.json().await.unwrap();
        assert_eq!(rcj["verified_facts_mutated"], false);
        g = rcj["ledger_generation"].as_u64().unwrap();
        if rid == "r_train" {
            train_res_id = rcj["residual_recorded"]["residual_id"]
                .as_str()
                .unwrap()
                .into();
        }
    }

    // Kill and cold-restart rena on the EXACT same DiskDataset directory!
    guard1.crash();
    let (_guard2, base2) = spawn_disk_sc(dir.path()).await;

    let led: Value = c
        .get(format!("{base2}/v1/api/lo/v1/datasets/default/ledger"))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        led["receipts"].as_array().unwrap().len(),
        3,
        "receipts must survive cold restart"
    );
    assert!(
        !led["residuals"].as_array().unwrap().is_empty(),
        "residuals must survive cold restart"
    );
    let g2 = led["ledger_generation"].as_u64().unwrap();

    // Submit non-retroactive EpochChangeProposal(valid_from_cursor=10), validate holdout, verify author 403, approve as admin.
    let patch_v2 = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RuleArrivalV2 a rmeta:Rule ;
    rmeta:inRuleSet sc:ScRules ;
    rmeta:supersedes sc:RuleArrivalV1 ;
    rmeta:validFrom 10 ;
    rmeta:srl "RULE { ?s sc:arrivalMicros ?y } WHERE { ?s sc:congestedArrival ?y }" .
"#;
    let sub = c
        .post(format!(
            "{base2}/v1/api/lo/v1/datasets/default/proposals/epoch"
        ))
        .basic_auth("east", Some("pw"))
        .json(&json!({
            "proposal_id": "ep_sc_v2",
            "base_epoch": 1,
            "cas_ledger_generation": g2,
            "valid_from_cursor": 10,
            "train_residual_ids": [train_res_id],
            "holdout_receipt_ids": ["r_h1", "r_h2"],
            "schema_delta_trig": patch_v2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        sub.status(),
        StatusCode::CREATED,
        "submit proposal: {}",
        sub.text().await.unwrap()
    );
    let subj: Value = sub.json().await.unwrap();
    let patch_sha = subj["patch_sha256"].as_str().unwrap().to_string();
    let g3 = subj["ledger_generation"].as_u64().unwrap();

    let vh = c
        .post(format!(
            "{base2}/v1/api/lo/v1/datasets/default/proposals/epoch/ep_sc_v2:validate-holdout"
        ))
        .basic_auth("east", Some("pw"))
        .json(&json!({ "cas_ledger_generation": g3 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        vh.status(),
        StatusCode::OK,
        "validate holdout: {}",
        vh.text().await.unwrap()
    );
    let g4 = vh.json::<Value>().await.unwrap()["ledger_generation"]
        .as_u64()
        .unwrap();

    let denied = c
        .post(format!("{base2}/v1/api/lo/v1/datasets/default/proposals/epoch/ep_sc_v2:approve"))
        .basic_auth("east", Some("pw"))
        .json(&json!({ "expected_base_epoch": 1, "cas_ledger_generation": g4, "expected_patch_sha256": patch_sha }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let ok = c
        .post(format!("{base2}/v1/api/lo/v1/datasets/default/proposals/epoch/ep_sc_v2:approve"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({ "expected_base_epoch": 1, "cas_ledger_generation": g4, "expected_patch_sha256": patch_sha }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok.status(),
        StatusCode::OK,
        "approve: {}",
        ok.text().await.unwrap()
    );
    let okj: Value = ok.json().await.unwrap();
    assert_eq!(okj["new_epoch"], 2);
    assert_eq!(okj["historical_epochs_mutated"], false);

    // Non-retroactive schema epoch inspection: Epoch 1 still intact, Epoch 2 active.
    let s1: Value = c
        .get(format!(
            "{base2}/v1/api/lo/v1/datasets/default/schema?epoch=1&format=trig"
        ))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s2: Value = c
        .get(format!(
            "{base2}/v1/api/lo/v1/datasets/default/schema?epoch=2&format=trig"
        ))
        .basic_auth("admin", Some("pw"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s1["epoch"], 1);
    assert!(!s1["content"].as_str().unwrap().contains("RuleArrivalV2"));
    assert_eq!(s2["epoch"], 2);
    assert!(s2["content"].as_str().unwrap().contains("RuleArrivalV2"));
}

// 覆盖:§causal-execution#RENA-CE-L2-01 SC-A05 (T-05, T-12)
#[tokio::test]
async fn sc_a05_rls_cross_surface_and_admin_explicit_deny() {
    let dir = TempDir::new().unwrap();
    let (_g, base) = spawn_disk_sc(dir.path()).await;
    let c = http_client();
    seed_sc_world(&c, &base).await;

    let u = c
        .post(format!("{base}/dataset/default/update"))
        .basic_auth("admin", Some("pw"))
        .header("Content-Type", "application/sparql-update")
        .body("PREFIX sc: <https://example.org/sc#> INSERT DATA { GRAPH <urn:secret:south> { sc:SouthPlan sc:note \"top-secret\" . } }")
        .send()
        .await
        .unwrap();
    assert!(u.status().is_success());

    let mk = c
        .put(format!("{base}/v1/api/lo/v1/datasets/default/admin/markings"))
        .basic_auth("admin", Some("pw"))
        .json(&json!({
            "marking_policy_enabled": true,
            "rules": [
                { "target": { "kind": "named_graph", "graph_iri": "urn:secret:south" }, "required_markings": ["DEPT_SOUTH"], "denied_markings": [] },
                { "target": { "kind": "entity", "entity_iri": "https://example.org/sc#WhSouth" }, "required_markings": ["DEPT_SOUTH"], "denied_markings": [] },
                { "target": { "kind": "predicate", "predicate_iri": "https://example.org/sc#floorPrice" }, "required_markings": ["DEPT_EAST"], "denied_markings": ["DENY_FLOOR_PRICE"] }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(mk.status(), StatusCode::OK);

    // 1. East principal sees ZERO WhSouth / urn:secret:south across all whitelisted surfaces (incl. ?ablate=true & MCP).
    let fq = c
        .get(format!("{base}/dataset/default/sparql"))
        .query(&[("query", "SELECT ?s ?p ?o WHERE { ?s ?p ?o }")])
        .basic_auth("east", Some("pw"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(fq.contains("WhEast"));
    assert!(!fq.contains("WhSouth"));

    let gsp = c
        .get(format!(
            "{base}/dataset/default/data?graph=urn%3Asecret%3Asouth"
        ))
        .basic_auth("east", Some("pw"))
        .send()
        .await
        .unwrap();
    assert_eq!(gsp.status(), StatusCode::NOT_FOUND);

    let lq = c
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical/sparql"
        ))
        .query(&[("query", "SELECT ?s ?p ?o WHERE { ?s ?p ?o }")])
        .basic_auth("east", Some("pw"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(lq.contains("WhEast"));
    assert!(!lq.contains("WhSouth"));

    let awk = c
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/awaken?ablate=true"
        ))
        .basic_auth("east", Some("pw"))
        .json(&json!({ "focus": ["https://example.org/sc#EastOps"], "cursor": 1 }))
        .send()
        .await
        .unwrap();
    assert!(awk.status().is_success());
    assert!(!awk.text().await.unwrap().contains("WhSouth"));

    let evo_east = c
        .post(format!("{base}/v1/api/lo/v1/datasets/default/evolve"))
        .basic_auth("east", Some("pw"))
        .json(&json!({
            "ref": "canonical",
            "schedule_events": [],
            "horizon": {
                "advance_sim_time": 0.5,
                "max_ticks": 4,
                "ode_solver_id": "rena.solver.discrete_event.v1",
                "integration_dt": 0.1,
                "root_tol": 1e-9,
                "max_substeps": 100,
                "max_hybrid_hops": 4,
                "tie_break": "priority_then_lexical"
            },
            "dry_run": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(evo_east.status(), StatusCode::OK, "east evolve dry-run");
    assert!(
        !evo_east.text().await.unwrap().contains("WhSouth"),
        "east /lo/evolve leaked WhSouth"
    );

    let mcp_awk = call_mcp_with_auth(
        &c,
        &base,
        "agent_east",
        "pw",
        "lo_awaken",
        json!({
            "focus": ["https://example.org/sc#EastOps"],
            "caller_scope_actor": "https://example.org/sc#EastOps",
            "cursor": 1
        }),
    )
    .await;
    assert!(!mcp_awk.to_string().contains("WhSouth"));

    // 2. Non-whitelisted Fuseki endpoints hard-rejected 403 direct_unmediated_endpoint_forbidden.
    for (method, path) in [
        ("GET", "/dataset/default/export"),
        ("POST", "/dataset/default/shacl"),
        ("GET", "/dataset/default/agent/stream"),
        ("GET", "/dataset/default/explain"),
        ("GET", "/dataset/default/service-description"),
        ("POST", "/dataset/default/update"),
    ] {
        let req = match method {
            "GET" => c.get(format!("{base}{path}")),
            "POST" => c.post(format!("{base}{path}")).body(""),
            _ => unreachable!(),
        };
        let r = req.basic_auth("east", Some("pw")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            r.json::<Value>().await.unwrap()["error"]["code"],
            "direct_unmediated_endpoint_forbidden"
        );
    }

    // 3. SystemAdmin with explicit deny=DENY_FLOOR_PRICE is blocked from floorPrice (ExplicitDeny > Allow).
    let adm_d = c
        .get(format!("{base}/dataset/default/sparql"))
        .query(&[(
            "query",
            "SELECT ?s ?p ?o WHERE { ?s <https://example.org/sc#floorPrice> ?o }",
        )])
        .basic_auth("admin_deny", Some("pw"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !adm_d.contains("98.5") && !adm_d.contains("88"),
        "admin explicit deny bypassed: {adm_d}"
    );

    let adm_d_lo = c
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical/sparql"
        ))
        .query(&[(
            "query",
            "SELECT ?s ?o WHERE { ?s <https://example.org/sc#floorPrice> ?o }",
        )])
        .basic_auth("admin_deny", Some("pw"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !adm_d_lo.contains("98.5") && !adm_d_lo.contains("88"),
        "lo sparql admin deny bypassed: {adm_d_lo}"
    );
}
