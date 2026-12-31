use reqwest::header;
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

fn ensure_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind free loopback port")
        .local_addr()
        .expect("local addr")
        .port()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
        .expect("reqwest client")
}

async fn spawn_rena(args: &[String]) -> (ChildGuard, String) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let mut full = vec!["serve".to_string(), "--port".into(), port.to_string()];
    full.extend(args.iter().cloned());

    let child = Command::new(bin)
        .args(&full)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rena");
    let mut guard = ChildGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let client = http_client();

    for _ in 0..150 {
        if let Ok(Some(status)) = guard.0.try_wait() {
            panic!("rena exited unexpectedly ({status}) with args {full:?}");
        }
        if client
            .get(format!("{base}/v1/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().as_u16() == 200)
        {
            return (guard, base);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("rena did not become healthy on /v1/health within 15s");
}

const WIND_SCHEMA: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/lo#> .

ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:ChannelA rdfs:subClassOf rmeta:Perspective ;
    rmeta:maxFanout 8 ;
    rmeta:bridgeable true .

ex:signalDim rdfs:subPropertyOf rmeta:signal .
ex:RiskSignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.7"^^xsd:decimal .
ex:TrustSignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.5"^^xsd:decimal .

ex:Ruleset1 a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/lo#>\n" .

ex:RiskRule a rmeta:Rule ;
    rmeta:inRuleSet ex:Ruleset1 ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?s ex:RiskSignal "true" } WHERE { ?s ex:status "alert" . }
""" .

ex:TrustRule a rmeta:Rule ;
    rmeta:inRuleSet ex:Ruleset1 ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?s ex:TrustSignal "true" } WHERE { ?s ex:status "stable" . }
""" .
"#;

fn json_quad(s: &str, p: &str, o_lit: &str) -> Value {
    json!({
        "s": { "kind": "iri", "value": s },
        "p": p,
        "o": { "kind": "literal", "lexical": o_lit }
    })
}

#[tokio::test]
async fn lo_v2_windtunnel_mode_u_feed_ripple_gc_reconcile_and_concurrency_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    // 1. OpenAPI 发现校验（含 Wave 2 全部路由）
    let openapi: Value = client
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .expect("GET openapi")
        .json()
        .await
        .expect("openapi json");
    let paths_str = openapi["paths"].to_string();
    for needle in [
        "/v1/api/lo/v1/datasets/{dataset}/ripple",
        "/v1/api/lo/v1/datasets/{dataset}/feed",
        "/v1/api/lo/v1/datasets/{dataset}/refs/{ref}:fork",
        "/v1/api/lo/v1/datasets/{dataset}/refs/canonical:reconcile",
        "/v1/api/lo/v1/datasets/{dataset}/commit",
    ] {
        assert!(paths_str.contains(needle), "missing path {needle}");
    }

    // 2. Mode U 多命名图发布 + 不可变锁 409 + PATCH 缺先决条件 428
    let put_u = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .json(&json!({
            "payload": WIND_SCHEMA,
            "format": "turtle",
            "authority_mode": "upstream",
            "canonical_graphs": ["urn:g:story", "urn:g:actors"]
        }))
        .send()
        .await
        .expect("PUT schema");
    assert_eq!(put_u.status(), StatusCode::OK);
    let put_u_json: Value = put_u.json().await.expect("put json");
    assert_eq!(put_u_json["authority_mode"], "upstream");
    assert_eq!(
        put_u_json["canonical_graphs"],
        json!(["urn:g:actors", "urn:g:story"])
    );

    // 使用网关双别名路径 `/v1/datasets/default/lo/*` 测试 428 与 409
    let patch_missing = client
        .patch(format!("{base}/v1/datasets/default/lo/schema"))
        .json(&json!({ "payload": WIND_SCHEMA, "format": "turtle" }))
        .send()
        .await
        .expect("PATCH missing precondition");
    assert_eq!(patch_missing.status(), StatusCode::PRECONDITION_REQUIRED);

    let flip_mode = client
        .patch(format!("{base}/v1/datasets/default/lo/schema"))
        .header(header::IF_MATCH, "\"epoch:1\"")
        .json(&json!({
            "payload": WIND_SCHEMA,
            "format": "turtle",
            "authority_mode": "rena"
        }))
        .send()
        .await
        .expect("PATCH flip mode");
    assert_eq!(flip_mode.status(), StatusCode::CONFLICT);

    let u_commit = client
        .post(format!("{base}/v1/datasets/default/lo/commit"))
        .json(&json!({ "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert")] }))
        .send()
        .await
        .expect("Mode U canonical commit");
    assert_eq!(u_commit.status(), StatusCode::CONFLICT);

    // 3. 标准 W3C SPARQL Update 写正典命名图 -> /lo/feed & /lo/awaken 立即感知
    let sparql_upd = r#"
PREFIX ex: <https://example.org/lo#>
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
INSERT DATA {
    GRAPH <urn:g:story> {
        ex:N1 ex:status "stable" ;
              rmeta:cursor "5"^^xsd:nonNegativeInteger .
    }
}
"#;
    let upd = client
        .post(format!("{base}/dataset/default/update"))
        .header(header::CONTENT_TYPE, "application/sparql-update")
        .body(sparql_upd)
        .send()
        .await
        .expect("POST /default/update");
    let upd_status = upd.status();
    let upd_text = upd.text().await.unwrap_or_default();
    assert!(
        upd_status.is_success(),
        "SPARQL update: {upd_status} body={upd_text}"
    );

    let feed1: Value = client
        .get(format!("{base}/v1/api/lo/v1/datasets/default/feed?since=0"))
        .send()
        .await
        .expect("GET feed")
        .json()
        .await
        .expect("feed json");
    let gen1 = feed1["latest_generation"].as_u64().expect("latest_gen");
    assert!(gen1 > 0);
    assert!(!feed1["events"].as_array().unwrap().is_empty());

    let awk_base: Value = client
        .post(format!("{base}/v1/datasets/default/lo/awaken"))
        .json(&json!({ "focus": ["https://example.org/lo#N1"], "cursor": 1 }))
        .send()
        .await
        .expect("POST awaken")
        .json()
        .await
        .expect("awaken json");
    assert_eq!(awk_base["meta"]["cache_hit"], false);
    assert!(!awk_base["signal_facets"].as_array().unwrap().is_empty());

    // 4. :fork + /ripple 聚类 & 零污染校验
    let forked = client
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical:fork"
        ))
        .json(&json!({ "kind": "overlay", "name": "ov_keep", "ttl_ms": 5000 }))
        .send()
        .await
        .expect("POST :fork");
    assert_eq!(forked.status(), StatusCode::OK);
    assert!(forked.headers().get(header::ETAG).is_some());

    let ripple: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "focus": ["https://example.org/lo#N1"],
            "cursor": 1,
            "candidates": [
                { "id": "cand1", "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert")] },
                { "id": "cand2", "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert"), json_quad("https://example.org/lo#N1", "https://example.org/lo#note", "x")] },
                { "id": "cand3", "deletes": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "stable")] }
            ]
        }))
        .send()
        .await
        .expect("POST /ripple")
        .json()
        .await
        .expect("ripple json");
    assert!(ripple.get("recommended").is_none());
    assert!(!ripple["pareto_frontier"].as_array().unwrap().is_empty());
    assert_eq!(ripple["clusters"].as_array().unwrap().len(), 2);

    let awk_after: Value = client
        .post(format!("{base}/v1/datasets/default/lo/awaken"))
        .json(&json!({ "focus": ["https://example.org/lo#N1"], "cursor": 1 }))
        .send()
        .await
        .expect("POST awaken after ripple")
        .json()
        .await
        .expect("awaken after json");
    assert_eq!(awk_after["signal_facets"], awk_base["signal_facets"]);
    assert_eq!(awk_after["meta"]["cache_hit"], true);

    // 5. 配额超限 429 + TTL 到期 GC -> 409 ref_expired + DELETE -> 404
    let q_put = client
        .put(format!("{base}/v1/api/lo/v1/datasets/default/admin/quota"))
        .json(&json!({ "max_active_overlays": 2, "default_overlay_ttl_ms": 15, "max_overlay_ttl_ms": 5000 }))
        .send()
        .await
        .expect("PUT quota");
    assert_eq!(q_put.status(), StatusCode::OK);

    let ov_short = client
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical:fork"
        ))
        .json(&json!({ "kind": "overlay", "name": "ov_short", "ttl_ms": 15 }))
        .send()
        .await
        .expect("fork short");
    assert_eq!(ov_short.status(), StatusCode::OK);

    let ov_quota = client
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical:fork"
        ))
        .json(&json!({ "kind": "overlay", "name": "ov_over", "ttl_ms": 5000 }))
        .send()
        .await
        .expect("fork quota");
    assert_eq!(ov_quota.status(), StatusCode::TOO_MANY_REQUESTS);
    let q_err: Value = ov_quota.json().await.expect("429 json");
    assert_eq!(q_err["error"]["code"], "QUOTA_EXCEEDED");

    tokio::time::sleep(Duration::from_millis(35)).await;
    let gc_res: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/admin/gc"))
        .send()
        .await
        .expect("POST admin/gc")
        .json()
        .await
        .expect("gc json");
    assert!(gc_res["swept"].as_u64().unwrap() >= 1);

    let expired_get = client
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/overlay:ov_short"
        ))
        .send()
        .await
        .expect("GET expired ref");
    assert_eq!(expired_get.status(), StatusCode::CONFLICT);
    let exp_json: Value = expired_get.json().await.expect("exp json");
    assert_eq!(exp_json["error"]["code"], "ref_expired");

    let del_keep = client
        .delete(format!("{base}/v1/api/lo/v1/datasets/default/refs/ov_keep"))
        .send()
        .await
        .expect("DELETE ov_keep");
    assert_eq!(del_keep.status(), StatusCode::OK);
    let get_deleted = client
        .get(format!("{base}/v1/api/lo/v1/datasets/default/refs/ov_keep"))
        .send()
        .await
        .expect("GET deleted");
    assert_eq!(get_deleted.status(), StatusCode::NOT_FOUND);

    // 6. Mode U canonical:reconcile 幂等重算与单调递增 Feed
    let rec1: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/refs/canonical:reconcile"))
        .json(&json!({ "cursor_watermark": 5, "mode": "truncate_and_recompute", "idempotency_key": "e2e-r1" }))
        .send()
        .await
        .expect("POST :reconcile")
        .json()
        .await
        .expect("reconcile json");
    assert_eq!(rec1["idempotent_replay"], false);
    let rec_gen = rec1["reconciled_generation"].as_u64().unwrap();
    assert!(rec_gen > gen1);

    let rec2: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/refs/canonical:reconcile"))
        .json(&json!({ "cursor_watermark": 5, "mode": "truncate_and_recompute", "idempotency_key": "e2e-r1" }))
        .send()
        .await
        .expect("POST :reconcile replay")
        .json()
        .await
        .expect("reconcile replay json");
    assert_eq!(rec2["idempotent_replay"], true);
    assert_eq!(rec2["reconciled_generation"], rec_gen);

    let rec_ahead = client
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/refs/canonical:reconcile"
        ))
        .json(&json!({
            "cursor_watermark": 3,
            "mode": "truncate_and_recompute",
            "idempotency_key": "e2e-r-ahead"
        }))
        .send()
        .await
        .expect("POST :reconcile ahead");
    assert_eq!(rec_ahead.status(), StatusCode::CONFLICT);
    let rec_ahead_json: Value = rec_ahead.json().await.expect("rec_ahead json");
    assert_eq!(
        rec_ahead_json["error"]["code"],
        "canonical_cursor_ahead_of_watermark"
    );

    let feed2: Value = client
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/feed?since={gen1}"
        ))
        .send()
        .await
        .expect("GET feed2")
        .json()
        .await
        .expect("feed2 json");
    assert!(feed2["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event_kind"] == "cursor_reconciled"));

    // 7. 动态新建 Mode R 数据集 + CAS 428 / 200
    let mk_ds = client
        .post(format!("{base}/v1/datasets"))
        .json(&json!({ "name": "mode_r_e2e" }))
        .send()
        .await
        .expect("POST /v1/datasets");
    assert!(mk_ds.status().is_success(), "{}", mk_ds.status());
    let put_r = client
        .put(format!(
            "{base}/v1/datasets/mode_r_e2e/lo/schema?expected_epoch=0"
        ))
        .json(&json!({ "payload": WIND_SCHEMA, "format": "turtle", "authority_mode": "rena" }))
        .send()
        .await
        .expect("PUT mode_r schema");
    assert_eq!(put_r.status(), StatusCode::OK);
    let no_cas = client
        .post(format!("{base}/v1/datasets/mode_r_e2e/lo/commit"))
        .json(&json!({ "adds": [json_quad("https://example.org/lo#N2", "https://example.org/lo#status", "alert")] }))
        .send()
        .await
        .expect("Mode R commit no CAS");
    assert_eq!(no_cas.status(), StatusCode::PRECONDITION_REQUIRED);

    let can_r: Value = client
        .get(format!("{base}/v1/datasets/mode_r_e2e/lo/refs/canonical"))
        .send()
        .await
        .expect("GET mode_r canonical")
        .json()
        .await
        .expect("can_r json");
    let can_r_gen = can_r["base_state_generation"].as_u64().unwrap();
    let ok_cas = client
        .post(format!("{base}/v1/datasets/mode_r_e2e/lo/commit"))
        .header(header::IF_MATCH, format!("\"canonical:{can_r_gen}\""))
        .json(&json!({ "adds": [json_quad("https://example.org/lo#N2", "https://example.org/lo#status", "alert")] }))
        .send()
        .await
        .expect("Mode R commit with CAS");
    assert_eq!(ok_cas.status(), StatusCode::OK);
    let r_feed: Value = client
        .get(format!("{base}/v1/datasets/mode_r_e2e/lo/feed?since=0"))
        .send()
        .await
        .expect("mode_r feed")
        .json()
        .await
        .expect("r_feed json");
    assert!(r_feed["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event_kind"] == "canonical_updated"));

    // 放宽配额供高并发测试使用
    client
        .put(format!("{base}/v1/api/lo/v1/datasets/default/admin/quota"))
        .json(&json!({ "max_active_overlays": 64, "max_active_branches": 64, "max_total_transient_refs": 128 }))
        .send()
        .await
        .expect("relax quota");

    // 8. 16 并发混合 HTTP 读写（awaken / ripple / feed / fork+delete / SPARQL Update）：0 死锁、0 5xx
    let base_arc = Arc::new(base);
    let client_arc = Arc::new(client);
    let mut handles = Vec::new();
    for worker_id in 0..16usize {
        let b = Arc::clone(&base_arc);
        let c = Arc::clone(&client_arc);
        handles.push(tokio::spawn(async move {
            match worker_id % 4 {
                0 => {
                    let r = c
                        .post(format!("{b}/v1/api/lo/v1/datasets/default/awaken"))
                        .json(&json!({ "focus": ["https://example.org/lo#N1"], "cursor": 1 }))
                        .send()
                        .await
                        .expect("conc awaken");
                    assert!(r.status().as_u16() < 500, "awaken status {}", r.status());
                }
                1 => {
                    let r = c
                        .post(format!("{b}/v1/api/lo/v1/datasets/default/ripple"))
                        .json(&json!({ "cursor": 1, "candidates": [{ "id": "conc", "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert")] }] }))
                        .send()
                        .await
                        .expect("conc ripple");
                    assert!(r.status().as_u16() < 500, "ripple status {}", r.status());
                }
                2 => {
                    let fk: Value = c
                        .post(format!("{b}/v1/api/lo/v1/datasets/default/refs/canonical:fork"))
                        .json(&json!({ "kind": "overlay", "name": format!("cov-{worker_id}"), "ttl_ms": 5000 }))
                        .send()
                        .await
                        .expect("conc fork")
                        .json()
                        .await
                        .expect("conc fork json");
                    if let Some(id) = fk.get("id").and_then(Value::as_str) {
                        let d = c
                            .delete(format!("{b}/v1/api/lo/v1/datasets/default/refs/{id}"))
                            .send()
                            .await
                            .expect("conc del");
                        assert!(d.status().as_u16() < 500);
                    }
                    let fd = c
                        .get(format!("{b}/v1/api/lo/v1/datasets/default/feed?since=0"))
                        .send()
                        .await
                        .expect("conc feed");
                    assert!(fd.status().as_u16() < 500);
                }
                _ => {
                    let u = c
                        .post(format!("{b}/dataset/default/update"))
                        .header(header::CONTENT_TYPE, "application/sparql-update")
                        .body(format!("INSERT DATA {{ GRAPH <urn:g:actors> {{ <https://example.org/lo#W{worker_id}> <https://example.org/lo#seq> \"{worker_id}\" }} }}"))
                        .send()
                        .await
                        .expect("conc sparql");
                    assert!(u.status().is_success(), "conc sparql {}", u.status());
                }
            }
        }));
    }
    for h in handles {
        h.await.expect("concurrent HTTP worker panicked");
    }
}

#[tokio::test]
async fn lo_v2_wave35_feed_256_plus_cursor_resync_and_zero_fake_slot_forced_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex:    <https://example.org/w35e2e#> .

ex:fProp a owl:FunctionalProperty .
ex:Signal1 rdfs:subPropertyOf rmeta:signal .
"#;
    let put_u = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .json(&json!({
            "payload": schema_ttl,
            "format": "turtle",
            "authority_mode": "upstream",
            "canonical_graphs": ["urn:g:story"]
        }))
        .send()
        .await
        .expect("PUT Mode U schema");
    assert_eq!(put_u.status(), StatusCode::OK);

    // 单事务写入双功能属性 IRI（无 rmeta:Open 槽）+ 260 个未知谓词各 3 条 -> >= 261 条派生事件
    let mut sparql_body = String::from(
        "PREFIX ex: <https://example.org/w35e2e#>\nINSERT DATA { GRAPH <urn:g:story> {\n  ex:Hero ex:fProp ex:LocA , ex:LocB .\n",
    );
    for i in 0..260u32 {
        for k in 0..3u32 {
            sparql_body.push_str(&format!("  ex:E_{i}_{k} ex:wild_{i} \"v_{k}\" .\n"));
        }
    }
    sparql_body.push_str("} }\n");

    let upd1 = client
        .post(format!("{base}/dataset/default/update"))
        .header(header::CONTENT_TYPE, "application/sparql-update")
        .body(sparql_body)
        .send()
        .await
        .expect("POST SPARQL update 1");
    let upd1_status = upd1.status();
    let upd1_text = upd1.text().await.unwrap_or_default();
    assert!(
        upd1_status.is_success(),
        "SPARQL update 1 failed: {upd1_status} body={upd1_text}"
    );

    // 游标逐页拉取直至 has_more == false
    let mut next_cursor: Option<String> = None;
    let mut first_cursor: Option<String> = None;
    let mut all_events = Vec::new();
    let mut last_next_since;
    loop {
        let mut req = client.get(format!("{base}/v1/api/lo/v1/datasets/default/feed"));
        req = match &next_cursor {
            Some(c) => req.query(&[("cursor", c.as_str()), ("limit", "50")]),
            None => req.query(&[("since", "0"), ("limit", "50")]),
        };
        let resp = req.send().await.expect("GET feed page");
        assert_eq!(resp.status(), StatusCode::OK);
        let page: Value = resp.json().await.expect("feed page json");
        assert_eq!(page["resync_required"], false);
        let events = page["events"].as_array().expect("events array");
        for ev in events {
            assert_ne!(
                ev["event_kind"], "slot_forced",
                "unexpected fake slot_forced: {ev}"
            );
        }
        if first_cursor.is_none() {
            first_cursor = page["next_cursor"].as_str().map(ToString::to_string);
        }
        all_events.extend(events.iter().cloned());
        last_next_since = page["next_since"].as_u64().expect("next_since");
        next_cursor = page["next_cursor"].as_str().map(ToString::to_string);
        if page["has_more"] == false {
            assert!(next_cursor.is_none());
            break;
        }
    }
    assert!(
        all_events.len() >= 261,
        "expected >= 261 feed events, got {}",
        all_events.len()
    );
    for pair in all_events.windows(2) {
        assert!(pair[1]["generation"].as_u64() > pair[0]["generation"].as_u64());
    }

    // 第二笔 SPARQL Update：末页 next_since 必须立刻收到 canonical_updated，且重放旧 cursor 触发 snapshot_advanced
    let upd2 = client
        .post(format!("{base}/dataset/default/update"))
        .header(header::CONTENT_TYPE, "application/sparql-update")
        .body("PREFIX ex: <https://example.org/w35e2e#>\nINSERT DATA { GRAPH <urn:g:story> { ex:Hero ex:status \"alert\" . } }")
        .send()
        .await
        .expect("POST SPARQL update 2");
    assert!(upd2.status().is_success());

    let feed_after: Value = client
        .get(format!("{base}/v1/api/lo/v1/datasets/default/feed"))
        .query(&[
            ("since", last_next_since.to_string()),
            ("limit", "50".to_string()),
        ])
        .send()
        .await
        .expect("GET feed after tx2")
        .json()
        .await
        .expect("feed after json");
    assert!(
        feed_after["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_kind"] == "canonical_updated"),
        "tx2 canonical_updated must not be swallowed: {feed_after}"
    );

    let stale = first_cursor.expect("first_cursor must exist");
    let resync_resp = client
        .get(format!("{base}/v1/api/lo/v1/datasets/default/feed"))
        .query(&[("cursor", stale.as_str()), ("limit", "50")])
        .send()
        .await
        .expect("GET stale cursor");
    assert_eq!(resync_resp.status(), StatusCode::OK);
    let resync_json: Value = resync_resp.json().await.expect("resync json");
    assert_eq!(resync_json["resync_required"], true);
    assert_eq!(resync_json["resync_reason"], "snapshot_advanced");
    assert!(resync_json["next_cursor"].is_null());

    let bad_resp = client
        .get(format!("{base}/v1/api/lo/v1/datasets/default/feed"))
        .query(&[("cursor", "not-a-valid-cursor")])
        .send()
        .await
        .expect("GET bad cursor");
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn lo_v2_wave35b_scoped_awaken_epistemic_isolation_and_op4_block_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/w35b#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:inRoom rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain ex:Actor .
ex:locProp a owl:FunctionalProperty .

ex:ClueSignal rdfs:subPropertyOf rmeta:signal ;
    rmeta:salience "0.8"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/w35b#>\n"^^rmeta:SRLText .

ex:ClueRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?s ex:ClueSignal ?o } WHERE { ?s ex:clue ?o }"^^rmeta:SRLText .
"#;

    let put = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .json(&json!({
            "payload": schema_ttl,
            "format": "turtle",
            "authority_mode": "rena"
        }))
        .send()
        .await
        .expect("PUT schema");
    assert_eq!(put.status(), StatusCode::OK);

    let sparql = r#"
PREFIX rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX xsd:   <http://www.w3.org/2001/XMLSchema#>
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX cog:   <https://rena.xingdongweitu.com/ns/cognition#>
PREFIX cog2:  <urn:rena:cognition:>
PREFIX ex:    <https://example.org/w35b#>

INSERT DATA {
    ex:Viewer a ex:Actor ; ex:inRoom ex:RoomA .
    ex:HereWitness a ex:Actor ; ex:inRoom ex:RoomA ;
        ex:clue "here_ok" , "denied_by_belief" .
    ex:AwayActor a ex:Actor ; ex:inRoom ex:RoomB ; ex:clue "away_secret" .
    [ rdf:reifies <<( ex:AwayActor ex:clue "away_secret" )>> ;
      rmeta:cursor "4"^^xsd:nonNegativeInteger ] .

    ex:HttpsPrivateActor a ex:Actor ; ex:inRoom ex:RoomA ;
        cog:visibility "private" ;
        ex:clue "https_private" .
    ex:UnknownTagActor a ex:Actor ; ex:inRoom ex:RoomA ;
        cog2:visibility "top_secret" ;
        ex:clue "top_secret" .

    ex:BTrue a rmeta:Belief ;
        rdf:reifies <<( ex:BelievedNode ex:clue "believed_ok" )>> ;
        rmeta:holder ex:Viewer ;
        rmeta:truthValue rmeta:True .

    ex:BFalse a rmeta:Belief ;
        rdf:reifies <<( ex:HereWitness ex:clue "denied_by_belief" )>> ;
        rmeta:holder ex:Viewer ;
        rmeta:truthValue rmeta:False .

    [ rdf:reifies <<( ex:DelivNode ex:clue "delivered_ok" )>> ;
      cog:visibleTo ex:Viewer ;
      rmeta:cursor "6"^^xsd:nonNegativeInteger ] .

    [ rdf:reifies <<( ex:FutureNode ex:clue "future_secret" )>> ;
      cog:visibleTo ex:Viewer ;
      rmeta:cursor "9"^^xsd:nonNegativeInteger ] .

    ex:SlotChoice a rmeta:Open ;
        rmeta:about ex:Viewer ;
        rmeta:onProperty ex:locProp ;
        rmeta:candidate ex:Hall , ex:Port ;
        rmeta:keepOpen 1 .
}
"#;

    let commit_r = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/commit"))
        .header("if-match", "1")
        .json(&json!({ "ref": "canonical", "sparql_update": sparql }))
        .send()
        .await
        .expect("POST /lo/commit");
    let commit_status = commit_r.status();
    let commit_body = commit_r.text().await.unwrap_or_default();
    assert_eq!(
        commit_status,
        StatusCode::OK,
        "commit failed: {commit_body}"
    );

    // 1. 全知视角对照：证明 open_slots 在基线场景下真实存在
    let omni_resp = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&json!({ "focus": ["https://example.org/w35b#Viewer"], "cursor": 6 }))
        .send()
        .await
        .expect("POST omniscient awaken");
    assert_eq!(omni_resp.status(), StatusCode::OK);
    let omni: Value = omni_resp.json().await.expect("omni json");
    assert_eq!(omni["open_slots"].as_array().unwrap().len(), 1);

    // 2. 受限角色视角：严密封堵 OP4 旁路 + 认知隔离 + 信念物化/屏蔽 + 游标投递
    let scoped_resp = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&json!({
            "focus": ["https://example.org/w35b#Viewer"],
            "cursor": 6,
            "caller_scope_actor": "https://example.org/w35b#Viewer"
        }))
        .send()
        .await
        .expect("POST scoped awaken");
    assert_eq!(scoped_resp.status(), StatusCode::OK);
    let scoped_text = scoped_resp.text().await.expect("scoped text");
    let scoped: Value = serde_json::from_str(&scoped_text).expect("scoped json");

    assert!(scoped["open_slots"].as_array().unwrap().is_empty());
    assert!(scoped["epistemic_gaps"].as_array().unwrap().is_empty());

    let sig_blob = serde_json::to_string(&scoped["signal_facets"]).unwrap();
    for expected in ["here_ok", "believed_ok", "delivered_ok"] {
        assert!(
            sig_blob.contains(expected),
            "missing expected signal '{expected}' in scoped signal_facets: {sig_blob}"
        );
    }
    assert!(
        !sig_blob.contains("denied_by_belief"),
        "Belief(False) must suppress positive rule trigger: {sig_blob}"
    );
    for forbidden in [
        "away_secret",
        "top_secret",
        "https_private",
        "future_secret",
        "cognition#visibility",
        "SlotChoice",
    ] {
        assert!(
            !scoped_text.contains(forbidden),
            "scoped HTTP response leaked '{forbidden}': {scoped_text}"
        );
    }
}

#[tokio::test]
async fn lo_v2_wave35c_windtunnel_op3_budget_and_pareto_preferences_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/w35c#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:signalDim rdfs:subPropertyOf rmeta:signal .
ex:RiskSignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.7"^^xsd:decimal .
ex:AllySignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.5"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/w35c#>\n"^^rmeta:SRLText .

ex:RiskRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?s ex:RiskSignal ?o } WHERE { ?s ex:alert ?o }"^^rmeta:SRLText .

ex:AllyRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?s ex:AllySignal ?o } WHERE { ?s ex:assist ?o }"^^rmeta:SRLText .

ex:DeriveSlotRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?s ex:slot \"derived_two\" } WHERE { ?s ex:triggerConflict \"yes\" }"^^rmeta:SRLText .

ex:SlotBoxShape a sh:NodeShape ;
    sh:targetClass ex:SlotBox ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    sh:property ex:SlotPropShape .

ex:SlotPropShape a sh:PropertyShape ;
    sh:path ex:slot ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger .

ex:WarnShape a sh:NodeShape ;
    sh:targetNode ex:W ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    sh:property ex:WarnPropShape .

ex:WarnPropShape a sh:PropertyShape ;
    sh:path ex:warnNote ;
    sh:maxCount 1 ;
    sh:severity sh:Warning ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger .
"#;

    let put = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .json(&json!({ "payload": schema_ttl, "format": "turtle", "authority_mode": "rena" }))
        .send()
        .await
        .expect("PUT schema");
    assert_eq!(put.status(), StatusCode::OK);

    let sparql = r#"
PREFIX cog: <https://rena.xingdongweitu.com/ns/cognition#>
PREFIX ex:  <https://example.org/w35c#>
INSERT DATA {
    ex:Viewer a ex:Actor .
    ex:PublicBox a ex:SlotBox ; ex:slot "pub1" .
    ex:SecretVault a ex:SlotBox ; cog:visibility "private" ; ex:slot "sec1" .
    ex:PreBrokenSecret a ex:SlotBox ; cog:visibility "private" ; ex:slot "pre1" , "pre2" .
    ex:W ex:warnNote "w1" .
    ex:FocusNode ex:link ex:B1 , ex:B2 .
    ex:B1 ex:link ex:Goal .
    ex:B2 ex:link ex:Goal .
}
"#;
    let commit = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/commit"))
        .header("if-match", "1")
        .json(&json!({ "ref": "canonical", "sparql_update": sparql }))
        .send()
        .await
        .expect("POST commit");
    assert_eq!(commit.status(), StatusCode::OK);

    // 1. 直接 + SRL后硬违规剔除 vs sh:Warning 放行
    let c1_resp = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "cursor": 5,
            "candidates": [
                { "id": "bad_direct", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:PublicBox ex:slot \"pub2\" .\n" },
                { "id": "bad_srl", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:PublicBox ex:triggerConflict \"yes\" .\n" },
                { "id": "warn_only", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:W ex:warnNote \"w2\" .\n" }
            ]
        }))
        .send()
        .await
        .expect("POST ripple 1");
    assert_eq!(c1_resp.status(), StatusCode::OK);
    let r1: Value = c1_resp.json().await.expect("ripple 1 json");
    assert_eq!(
        r1["excluded_infeasible_ids"],
        json!(["bad_direct", "bad_srl"])
    );
    assert_eq!(r1["pareto_frontier"], json!(["warn_only"]));
    let warn_c = r1["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "warn_only")
        .unwrap();
    assert_eq!(warn_c["conforms"], true);
    assert_eq!(warn_c["hard_violation_count"], 0);

    // 2. caller_scope_actor 受限角色脱敏拦截隐藏硬冲突且不漏密文
    let scoped_resp = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "cursor": 5,
            "caller_scope_actor": "https://example.org/w35c#Viewer",
            "candidates": [
                { "id": "bad_hidden", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:SecretVault ex:slot \"sec2\" .\n" },
                { "id": "innocent", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:PublicMemo ex:assist ex:Ally1 .\n" }
            ]
        }))
        .send()
        .await
        .expect("POST scoped ripple");
    assert_eq!(scoped_resp.status(), StatusCode::OK);
    let scoped_txt = scoped_resp.text().await.expect("scoped text");
    let scoped_j: Value = serde_json::from_str(&scoped_txt).expect("scoped json");
    assert_eq!(scoped_j["base_conforms"], true);
    assert_eq!(scoped_j["excluded_infeasible_ids"], json!(["bad_hidden"]));
    assert_eq!(scoped_j["pareto_frontier"], json!(["innocent"]));
    let hidden = scoped_j["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "bad_hidden")
        .unwrap();
    assert_eq!(hidden["conforms"], false);
    assert_eq!(hidden["hard_violation_count"], 1);
    assert_eq!(
        hidden["shacl_violations"][0]["shape_iri"],
        "urn:rena:lo:redacted-constraint"
    );
    assert_eq!(
        hidden["shacl_violations"][0]["focus_node"]["value"],
        "urn:rena:lo:redacted"
    );
    assert!(hidden["shacl_violations"][0]["path"].is_null());
    for secret in [
        "SecretVault",
        "sec1",
        "sec2",
        "PreBrokenSecret",
        "pre1",
        "cognition#visibility",
    ] {
        assert!(
            !scoped_txt.contains(secret),
            "E2E leaked '{secret}': {scoped_txt}"
        );
    }

    // 3. budget {1,1,1} vs {64,64,64} 在 /awaken 与 /ripple 零漂移 + 截断拆分
    let cands_b = json!([
        { "id": "cand_mitigate", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:P0 ex:memo \"ok\" .\n" },
        { "id": "cand_mid", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:P1 ex:assist \"a1\" .\n" },
        { "id": "cand_escalate", "adds_rdf": "@prefix ex: <https://example.org/w35c#> .\nex:P1 ex:alert \"x1\" . ex:P2 ex:alert \"x2\" .\n" }
    ]);
    let aw1: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&json!({
            "focus": ["https://example.org/w35c#FocusNode"],
            "target_anchors": ["https://example.org/w35c#Goal"],
            "cursor": 5,
            "budget": { "max_signals": 1, "max_dormant_nodes": 1, "max_bridges": 1 }
        }))
        .send()
        .await
        .expect("aw1")
        .json()
        .await
        .unwrap();
    assert_eq!(aw1["truncations"]["srl_compute_capped"], false);
    assert_eq!(aw1["truncations"]["ppr_beam_pruned"], false);
    assert_eq!(aw1["truncations"]["dormant_nodes_capped"], true);
    assert_eq!(aw1["truncations"]["ppr_bridges_capped"], true);
    assert_eq!(aw1["truncations"]["display_budget_truncated"], true);

    let rip1: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "focus": ["https://example.org/w35c#FocusNode"],
            "target_anchors": ["https://example.org/w35c#Goal"],
            "cursor": 5,
            "budget": { "max_signals": 1, "max_dormant_nodes": 1, "max_bridges": 1 },
            "candidates": cands_b
        }))
        .send()
        .await
        .expect("rip1")
        .json()
        .await
        .unwrap();
    let rip64: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "focus": ["https://example.org/w35c#FocusNode"],
            "target_anchors": ["https://example.org/w35c#Goal"],
            "cursor": 5,
            "budget": { "max_signals": 64, "max_dormant_nodes": 64, "max_bridges": 64 },
            "candidates": cands_b
        }))
        .send()
        .await
        .expect("rip64")
        .json()
        .await
        .unwrap();
    assert_eq!(
        rip1["candidates"][2]["facet_totals"],
        rip64["candidates"][2]["facet_totals"]
    );
    assert_eq!(
        rip1["candidates"][2]["added_signal_count"],
        rip64["candidates"][2]["added_signal_count"]
    );
    assert_eq!(
        rip1["candidates"][2]["dormant_node_count"],
        rip64["candidates"][2]["dormant_node_count"]
    );
    assert_eq!(
        rip1["candidates"][2]["dual_focus_bridge_count"],
        rip64["candidates"][2]["dual_focus_bridge_count"]
    );
    assert_eq!(
        rip1["candidates"][2]["cluster_id"],
        rip64["candidates"][2]["cluster_id"]
    );
    assert_eq!(
        rip1["pareto_frontier"],
        json!(["cand_mitigate", "cand_mid", "cand_escalate"])
    );
    assert_eq!(rip64["pareto_frontier"], rip1["pareto_frontier"]);

    // 4. 帕累托偏好翻转 + 非法 TargetBand 400
    let sig_dim = "https://example.org/w35c#signalDim";
    for (pref, expected) in [
        (
            json!({ "dimensions": { sig_dim: { "direction": "minimize" } } }),
            json!(["cand_mitigate"]),
        ),
        (
            json!({ "dimensions": { sig_dim: { "direction": "maximize" } } }),
            json!(["cand_escalate"]),
        ),
        (
            json!({ "dimensions": { sig_dim: { "direction": "target_band", "min": 0.4, "max": 0.9, "basis": "total" } } }),
            json!(["cand_mid"]),
        ),
    ] {
        let pr: Value = client
            .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
            .json(&json!({ "cursor": 5, "preferences": pref, "candidates": cands_b }))
            .send()
            .await
            .expect("pref ripple")
            .json()
            .await
            .unwrap();
        assert_eq!(pr["pareto_mode"], "preference_guided");
        assert_eq!(pr["pareto_frontier"], expected);
    }

    let bad_pref = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "cursor": 5,
            "preferences": { "dimensions": { sig_dim: { "direction": "target_band", "min": 2.0, "max": 1.0 } } },
            "candidates": cands_b
        }))
        .send()
        .await
        .expect("bad pref ripple");
    assert_eq!(bad_pref.status(), StatusCode::BAD_REQUEST);
}

fn parse_mcp_json_or_sse(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).expect("parse MCP JSON response");
    }
    for line in trimmed.lines().rev() {
        if let Some(payload) = line.trim().strip_prefix("data:") {
            let p = payload.trim();
            if p.starts_with('{') {
                return serde_json::from_str(p).expect("parse MCP SSE data JSON");
            }
        }
    }
    panic!("unrecognized MCP response body: {raw}");
}

async fn call_mcp_lo_tool(
    client: &reqwest::Client,
    base: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    let url = format!("{base}/mcp");
    let init = client
        .post(&url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "lo-phase1-e2e", "version": "0.1" }
            }
        }))
        .send()
        .await
        .expect("MCP initialize");
    assert_eq!(init.status(), StatusCode::OK);
    let sid = init
        .headers()
        .get("mcp-session-id")
        .expect("mcp-session-id")
        .to_str()
        .unwrap()
        .to_string();
    let ack = client
        .post(&url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .expect("MCP initialized");
    assert!(ack.status().is_success());

    let call = client
        .post(&url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": tool_name, "arguments": arguments }
        }))
        .send()
        .await
        .expect("MCP tools/call");
    assert_eq!(call.status(), StatusCode::OK);
    let outer = parse_mcp_json_or_sse(&call.text().await.unwrap());
    let text = outer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("unexpected MCP payload: {outer}"));
    serde_json::from_str(text).expect("parse LO tool inner JSON")
}

#[tokio::test]
async fn lo_v2_phase1_epistemic_receipt_http_and_mcp_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    let schema = format!(
        "{WIND_SCHEMA}\n\
         @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         @prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
         ex:SlotShape a sh:NodeShape ; sh:targetNode ex:CheckNode ; rmeta:validFrom 1 ; \
         sh:property [ sh:path ex:onlyVal ; sh:maxCount 1 ; sh:severity sh:Violation ; rmeta:validFrom 1 ] .\n"
    );
    let put = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .json(&json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }))
        .send()
        .await
        .expect("PUT schema");
    assert_eq!(put.status(), StatusCode::OK);

    let commit = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/commit"))
        .header(header::IF_MATCH, "1")
        .json(&json!({
            "ref": "canonical",
            "sparql_update": "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\nPREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\nPREFIX ex: <https://example.org/lo#>\nINSERT DATA { ex:Viewer a ex:Agent . ex:CheckNode ex:onlyVal \"v1\" . [ rdf:reifies <<( ex:CheckNode ex:onlyVal \"v1\" )>> ; rmeta:cursor 2 ] . }"
        }))
        .send()
        .await
        .expect("commit base");
    assert_eq!(commit.status(), StatusCode::OK);

    // 1. HTTP /awaken -> CERTIFIED_IN_K
    let awk_cert: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&json!({ "cursor": 5 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        awk_cert["epistemic_receipt"]["verdict"]["status"],
        "CERTIFIED_IN_K"
    );
    assert_eq!(awk_cert["epistemic_receipt"]["universal_assertion"], true);

    // 2. HTTP /awaken scoped_actor -> CONDITIONALLY_SUPPORTED
    let awk_cond: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&json!({ "cursor": 5, "caller_scope_actor": "https://example.org/lo#Viewer" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        awk_cond["epistemic_receipt"]["verdict"]["status"],
        "CONDITIONALLY_SUPPORTED"
    );

    // 3. HTTP /ripple with hard violation -> REFUTED_IN_K
    let rip_ref: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "cursor": 5,
            "candidates": [
                { "id": "ok", "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Other ex:status \"stable\" .\n" },
                { "id": "bad", "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:CheckNode ex:onlyVal \"v2\" .\n" }
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        rip_ref["base_epistemic_receipt"]["verdict"]["status"],
        "CERTIFIED_IN_K"
    );
    let bad = rip_ref["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "bad")
        .unwrap();
    assert_eq!(
        bad["epistemic_receipt"]["verdict"]["status"],
        "REFUTED_OR_INCONSISTENT"
    );
    assert_eq!(
        bad["epistemic_receipt"]["verdict"]["reason_code"],
        "REFUTED_IN_K"
    );

    // 4. MCP lo_awaken & lo_ripple with 7 binary factored pairs -> TRUNCATED_BUDGET
    let mut assumptions = Vec::new();
    let mut edges = Vec::new();
    let mut conjuncts = Vec::new();
    for i in 0..7 {
        let a = format!("a_{i:02}");
        let b = format!("b_{i:02}");
        let p = format!("P_{i:02}");
        assumptions.push(json!({ "id": a, "source": "mcp", "created_at_cursor": 5 }));
        assumptions.push(json!({ "id": b, "source": "mcp", "created_at_cursor": 5 }));
        edges.push(json!({
            "edge_id": format!("e_{i}_a"),
            "target_prop": p,
            "required_assumptions": [a],
            "negation_closed": true
        }));
        edges.push(json!({
            "edge_id": format!("e_{i}_b"),
            "target_prop": p,
            "required_assumptions": [b],
            "negation_closed": true
        }));
        conjuncts.push(p);
    }
    edges.push(json!({
        "edge_id": "e_root",
        "target_prop": "Q_mcp",
        "required_props": conjuncts,
        "negation_closed": true
    }));
    let fq7 = json!({
        "proposition_id": "Q_mcp",
        "assumptions": assumptions,
        "derivation_edges": edges
    });

    let mcp_awk = call_mcp_lo_tool(
        &client,
        &base,
        "lo_awaken",
        json!({ "dataset": "default", "cursor": 5, "factored_hypotheses": fq7 }),
    )
    .await;
    assert_eq!(
        mcp_awk["epistemic_receipt"]["verdict"]["status"],
        "TRUNCATED_BUDGET"
    );
    assert_eq!(mcp_awk["epistemic_receipt"]["universal_assertion"], false);

    let mcp_rip = call_mcp_lo_tool(
        &client,
        &base,
        "lo_ripple",
        json!({
            "dataset": "default",
            "cursor": 5,
            "factored_hypotheses": fq7,
            "candidates": [
                { "id": "c_ok", "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:M ex:status \"stable\" .\n" }
            ]
        }),
    )
    .await;
    assert_eq!(
        mcp_rip["base_epistemic_receipt"]["verdict"]["status"],
        "TRUNCATED_BUDGET"
    );
    assert_eq!(
        mcp_rip["candidates"][0]["epistemic_receipt"]["verdict"]["status"],
        "TRUNCATED_BUDGET"
    );
}

#[tokio::test]
async fn lo_v2_online_verify_http_and_mcp_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    let schema = format!(
        "{WIND_SCHEMA}\n\
         @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         ex:ValShape a sh:NodeShape ; sh:targetNode ex:CheckNode ; rmeta:validFrom 1 ; \
         sh:property [ sh:path ex:onlyVal ; sh:maxCount 1 ; sh:severity sh:Violation ; rmeta:validFrom 1 ] .\n"
    );
    let put = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .json(&json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }))
        .send()
        .await
        .expect("PUT schema");
    assert_eq!(put.status(), StatusCode::OK);

    // 1. Live HTTP POST /verify (discrete_transition + anti_self_licensing)
    let verify_http = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/verify"))
        .json(&json!({
            "action": "discrete_transition",
            "request": {
                "initial_stock": 2,
                "events": [
                    { "event_id": "f1", "tick": 1, "kind": { "kind": "fulfill", "amount": 2 } },
                    { "event_id": "r1", "tick": 2, "kind": { "kind": "replenish", "amount": 2 } },
                    { "event_id": "d1", "tick": 2, "kind": { "kind": "deduct", "amount": 2 } }
                ],
                "tie_break": "split_both_branches",
                "budget": { "max_steps": 2, "max_actions_per_step": 4, "max_branches": 16 }
            }
        }))
        .send()
        .await
        .expect("POST /verify");
    assert_eq!(verify_http.status(), StatusCode::OK);
    let v_json: Value = verify_http.json().await.expect("parse verify json");
    assert_eq!(v_json["action"], "discrete_transition");
    assert_eq!(v_json["report"]["c2_flags"]["has_positive_witness"], true);
    assert_eq!(v_json["report"]["c2_flags"]["has_negative_witness"], true);

    // 2. Live HTTP POST /verify with tampered challenge family -> HTTP 400 fail-closed
    let tamper_http = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/verify"))
        .json(&json!({
            "action": "anti_self_licensing",
            "proposal": {
                "proposal_id": "p_legit",
                "slot": "delta_fact_action",
                "target_predicates_written": ["ex:status"],
                "authorized_transition": false,
                "preconditions_met": true,
                "resource_deducted": true,
                "effective_cursor": 5,
                "current_cursor": 5
            },
            "protected": { "acceptance_predicates": ["sys:accepted"] },
            "fiber_certification": {
                "family": {
                    "family_version": "kv1",
                    "worlds": [
                        {
                            "world_id": "w1",
                            "hypothesis_holds": true,
                            "null_kind": "PositiveTarget",
                            "latent_state": { "tok": "1" },
                            "satisfies_verified_constraints": true
                        },
                        {
                            "world_id": "w2",
                            "hypothesis_holds": false,
                            "null_kind": "DuplicateOrRekey",
                            "latent_state": { "tok": "1" },
                            "satisfies_verified_constraints": true
                        }
                    ],
                    "mandatory_null_kinds": ["DuplicateOrRekey"]
                },
                "observer": {
                    "observer_version": "obs1",
                    "authorized_observable_fields": ["tok"],
                    "acquirable_field_costs": {}
                },
                "observed_record": { "tok": "1" },
                "coverage": {
                    "closure_complete": true,
                    "covered_sources": [],
                    "covered_predicates": [],
                    "valid_from_cursor": 0
                },
                "candidate_submitted_world_ids": ["w1"]
            }
        }))
        .send()
        .await
        .expect("POST tamper /verify");
    assert_eq!(tamper_http.status(), StatusCode::BAD_REQUEST);

    // 3. Live MCP lo_verify
    let mcp_v = call_mcp_lo_tool(
        &client,
        &base,
        "lo_verify",
        json!({
            "dataset": "default",
            "action": "anti_self_licensing",
            "proposal": {
                "proposal_id": "p_bypass",
                "slot": "delta_mech_evidence",
                "target_predicates_written": ["sys:accepted"],
                "authorized_transition": false,
                "preconditions_met": true,
                "resource_deducted": true,
                "effective_cursor": 5,
                "current_cursor": 5
            },
            "protected": { "acceptance_predicates": ["sys:accepted"] }
        }),
    )
    .await;
    assert_eq!(mcp_v["passed"], false);
    assert_eq!(mcp_v["decision"]["reason_code"], "SELF_LICENSING_VIOLATION");

    // 4. Live HTTP POST /ripple with verification.anti_self_licensing + verification.pass2_refutation
    let rip = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/ripple"))
        .json(&json!({
            "cursor": 5,
            "verification": {
                "anti_self_licensing": {
                    "protected": { "acceptance_predicates": ["https://example.org/lo#accepted"] }
                },
                "pass2_refutation": {
                    "pass2_enabled": true,
                    "spans": [
                        {
                            "span_id": 1, "source_id": "s1", "doc_version": "v1",
                            "byte_start": 0, "byte_end": 12, "chapter": 1, "cursor": 2,
                            "auth_scope": "public", "sha256": "s1",
                            "text": "e1 revoked",
                            "entity_keys": ["e1"], "event_tags": ["revoke"],
                            "polarity": "revocation", "confidence_bps": 9900
                        }
                    ],
                    "per_candidate_requests": {
                        "pass2_bad": {
                            "claim_id": "cl_e1",
                            "auth": { "caller_id": "u", "allowed_scopes": ["public"], "max_cursor": 5 },
                            "disjunctive_paths": [{ "path_id": "p1", "target_entities": ["e1"] }],
                            "budget": { "max_extra_spans": 16, "min_non_key_quota": 4, "max_recursion_depth": 2 },
                            "coverage_axes": {
                                "in_slice": true,
                                "authorized_sources_traversed": true,
                                "index_coverage_complete": true,
                                "entity_resolution_confirmed": true,
                                "closure_credential_present": true
                            }
                        }
                    }
                }
            },
            "candidates": [
                {
                    "id": "self_cheat",
                    "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:A ex:accepted \"true\" .\n"
                },
                {
                    "id": "pass2_bad",
                    "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:B ex:status \"stable\" .\n"
                },
                {
                    "id": "clean_ok",
                    "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:C ex:status \"stable\" .\n"
                }
            ]
        }))
        .send()
        .await
        .expect("POST /ripple with verification");
    assert_eq!(rip.status(), StatusCode::OK);
    let rjson: Value = rip.json().await.expect("parse ripple json");
    let excluded: Vec<&str> = rjson["excluded_infeasible_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(excluded.contains(&"self_cheat"));
    assert!(excluded.contains(&"pass2_bad"));
    assert_eq!(rjson["pareto_frontier"], json!(["clean_ok"]));
}
