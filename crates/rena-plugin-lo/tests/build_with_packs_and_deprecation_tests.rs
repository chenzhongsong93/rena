//! WP-5 (`#220`) Build-With 领域中立模板、`D2-B` 一步净身与 `staleness_weight` 截断前加权集成测试。

use rena_lo_engine::SchemaEpochService;
use rena_lo_ops::validate_staleness_weight;
use rena_lo_spi::{LoError, ALL_RMETA_VOCAB_IRIS, RMETA_SHAPES_TTL_RAW};
use rena_plugin_lo::spec::{
    OP_AWAKEN_POST, OP_COMMIT_POST, OP_FEED_GET, OP_SCHEMA_GET, OP_SCHEMA_PATCH, OP_SCHEMA_PUT,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, PluginCaller, PluginError, PluginRequest,
    RequestTransport,
};
use rena_rdf::parser::trig::TriGStarParser;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::Term;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn admin_caller() -> PluginCaller {
    PluginCaller {
        tenant: Some("default".into()),
        user: Some("admin".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::SystemAdmin,
        ..Default::default()
    }
}

fn make_req(
    op_id: &str,
    method: HttpVerb,
    resource: &str,
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
    body: Value,
) -> PluginRequest {
    PluginRequest {
        operation_id: op_id.into(),
        group: "lo".into(),
        version: "v1".into(),
        resource: resource.into(),
        dataset: Some("default".into()),
        http_method: method,
        path: format!("/v1/api/lo/v1/datasets/default/{resource}"),
        path_params: BTreeMap::new(),
        query_params: query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        body,
        caller: admin_caller(),
        transport: RequestTransport::Http,
        request_id: Some("wp5-pck".into()),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_string()))
            .collect(),
    }
}

// 覆盖:§causal-execution#RENA-CE-L2-07 PCK-INT-001 (T-01, T-02, T-10)
#[test]
fn pck_int_001_rmeta_v2_36_terms_4_shapes_14_tools_and_no_narrative_ext() {
    assert_eq!(ALL_RMETA_VOCAB_IRIS.len(), 36);
    let shape_quads: Vec<_> = TurtleStarParser
        .parse(RMETA_SHAPES_TTL_RAW.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse rmeta-shapes.ttl");
    let node_shapes = shape_quads
        .iter()
        .filter(|q| {
            q.p.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
                && matches!(&q.o, Term::NamedNode(n) if n.0 == "http://www.w3.org/ns/shacl#NodeShape")
        })
        .count();
    assert_eq!(
        node_shapes, 4,
        "rmeta-shapes.ttl must contain exactly 4 shapes"
    );

    SchemaEpochService::new()
        .boot_self_check()
        .expect("boot_self_check passes with 4 positive + 4 negative probes");

    let narrative_ext = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/build-with-packs/narrative-ext.ttl");
    assert!(
        !narrative_ext.exists(),
        "policy forbids shipping narrative-ext.ttl"
    );

    let plugin = LivingOntologyPlugin::open_memory().expect("open plugin");
    let resources = plugin.resources();
    let tools = plugin.mcp_tools();
    assert_eq!(resources.len(), 14);
    assert_eq!(tools.len(), 14);
    assert!(resources.iter().all(|r| r.name != "retcon"));
    assert!(tools.iter().all(|t| t.spec.name != "lo_retcon"));

    let err = plugin
        .handle(make_req(
            "lo.v1.retcon.post",
            HttpVerb::Post,
            "retcon",
            &[],
            &[],
            json!({}),
        ))
        .expect_err("removed /lo/retcon operation must return NotFound");
    assert!(matches!(err, PluginError::NotFound(_)));
}

// 覆盖:§causal-execution#RENA-CE-L2-07 PCK-INT-002 (T-10)
#[test]
fn pck_int_002_all_8_removed_rmeta_terms_rejected_with_422_on_put_and_patch() {
    let plugin = LivingOntologyPlugin::open_memory().expect("open plugin");
    let base_schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex:    <https://example.org/pck2#> .
ex:Operator rdfs:subClassOf rmeta:Perspective .
"#;
    let init = plugin
        .handle(make_req(
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[("expected_epoch", "0")],
            &[],
            json!({ "payload": base_schema, "format": "turtle", "authority_mode": "rena" }),
        ))
        .expect("init schema");
    assert_eq!(init.status, 200);

    let removed_terms = [
        ("Audience", "ex:BadViewer rdfs:subClassOf rmeta:Audience ."),
        ("Commitment", "ex:BadTask a rmeta:Commitment ."),
        ("setup", "ex:BadTask rmeta:setup \"init\" ."),
        ("payoff", "ex:BadTask rmeta:payoff \"done\" ."),
        ("dueBy", "ex:BadTask rmeta:dueBy 10 ."),
        ("dormancyWindow", "ex:BadNode rmeta:dormancyWindow 5 ."),
        ("tensionCharge", "ex:BadSlot rmeta:tensionCharge \"0.5\" ."),
        ("drift", "ex:BadSlot rmeta:drift \"0.2\" ."),
    ];
    for (local, stmt) in removed_terms {
        let ttl = format!(
            "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n\
             @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             @prefix ex: <https://example.org/pck2#> .\n{stmt}\n"
        );
        for (op_id, method, headers) in [
            (OP_SCHEMA_PUT, HttpVerb::Put, vec![]),
            (
                OP_SCHEMA_PATCH,
                HttpVerb::Patch,
                vec![("if-match", "\"epoch:1\"")],
            ),
        ] {
            let resp = plugin
                .handle(make_req(
                    op_id,
                    method,
                    "schema",
                    &[],
                    &headers,
                    json!({ "payload": ttl, "format": "turtle" }),
                ))
                .expect("handled");
            assert_eq!(
                resp.status, 422,
                "term={local} op={op_id} body={}",
                resp.body
            );
            assert_eq!(
                resp.body["error"]["code"], "removed_rmeta_primitive",
                "term={local} op={op_id}"
            );
            let hint = resp.body["error"]["details"]["replacement_hint"]
                .as_str()
                .unwrap_or("");
            assert!(
                !hint.is_empty(),
                "term={local} missing replacement_hint: {}",
                resp.body
            );
        }
    }
}

// 覆盖:§causal-execution#RENA-CE-L2-07 PCK-INT-003 (T-10)
#[test]
fn pck_int_003_staleness_weight_validation_and_pre_truncation_topbar_boost() {
    for bad in [-0.1_f64, 4.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let err = validate_staleness_weight(Some(bad)).expect_err("must reject invalid weight");
        assert!(
            matches!(err, LoError::BadRequest { ref code, .. } if code == "invalid_request_field")
        );
    }
    assert!(validate_staleness_weight(Some(-0.0))
        .expect("normalize -0.0")
        .is_sign_positive());

    let plugin = LivingOntologyPlugin::open_memory().expect("open plugin");
    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/pck3#> .

ex:OpsUnit rdfs:subClassOf rmeta:Perspective .
ex:strongLink rmeta:salience "1.0"^^xsd:decimal .
ex:weakLink rmeta:salience "0.4"^^xsd:decimal .
ex:SilentSupplier rmeta:stalenessWindow 5 .
"#;
    assert_eq!(
        plugin
            .handle(make_req(
                OP_SCHEMA_PUT,
                HttpVerb::Put,
                "schema",
                &[("expected_epoch", "0")],
                &[],
                json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }),
            ))
            .unwrap()
            .status,
        200
    );

    let seed = plugin
        .handle(make_req(
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[("if-match", "1")],
            json!({
                "ref": "canonical",
                "sparql_update": r#"
PREFIX ex:    <https://example.org/pck3#>
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX xsd:   <http://www.w3.org/2001/XMLSchema#>
INSERT DATA {
  ex:Hub a ex:OpsUnit ;
      ex:strongLink ex:FreshHigh ;
      ex:weakLink ex:StaleLow ;
      ex:weakLink ex:StaleFallback .
  ex:FreshHigh rmeta:cursor "24"^^xsd:nonNegativeInteger .
  ex:StaleLow a ex:SilentSupplier ; rmeta:cursor "2"^^xsd:nonNegativeInteger .
  ex:StaleFallback rmeta:cursor "2"^^xsd:nonNegativeInteger .
}
"#
            }),
        ))
        .unwrap();
    assert_eq!(seed.status, 200, "seed={}", seed.body);

    for bad_w in [-0.1, 4.1] {
        let r = plugin
            .handle(make_req(
                OP_AWAKEN_POST,
                HttpVerb::Post,
                "awaken",
                &[],
                &[],
                json!({ "focus": ["https://example.org/pck3#Hub"], "cursor": 25, "staleness_weight": bad_w }),
            ))
            .unwrap();
        assert_eq!(r.status, 400);
        assert_eq!(r.body["error"]["code"], "invalid_request_field");
    }

    // staleness_weight=0.0 -> Top-1 is FreshHigh; -0.0 hits cache of 0.0
    let w0 = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({
                "focus": ["https://example.org/pck3#Hub"],
                "cursor": 25,
                "staleness_weight": 0.0,
                "budget": { "max_dormant_nodes": 1 }
            }),
        ))
        .unwrap();
    assert_eq!(w0.status, 200);
    assert_eq!(w0.body["dormant_nodes"].as_array().unwrap().len(), 1);
    assert_eq!(
        w0.body["dormant_nodes"][0]["iri"],
        "https://example.org/pck3#FreshHigh"
    );
    assert_eq!(w0.body["dormant_nodes"][0]["staleness_gain"], 0.0);

    let w_neg0 = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({
                "focus": ["https://example.org/pck3#Hub"],
                "cursor": 25,
                "staleness_weight": -0.0,
                "budget": { "max_dormant_nodes": 1 }
            }),
        ))
        .unwrap();
    assert_eq!(w_neg0.status, 200);
    assert_eq!(w_neg0.body["meta"]["cache_hit"], true);

    // staleness_weight=4.0 -> StaleLow boosted BEFORE Top-1 truncation
    let w4 = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({
                "focus": ["https://example.org/pck3#Hub"],
                "cursor": 25,
                "staleness_weight": 4.0,
                "budget": { "max_dormant_nodes": 1 }
            }),
        ))
        .unwrap();
    assert_eq!(w4.status, 200);
    assert_eq!(w4.body["dormant_nodes"].as_array().unwrap().len(), 1);
    assert_eq!(
        w4.body["dormant_nodes"][0]["iri"],
        "https://example.org/pck3#StaleLow"
    );
    assert_eq!(w4.body["dormant_nodes"][0]["staleness_gain"], 2.0);
    assert_eq!(w4.body["truncations"]["dormant_nodes_capped"], true);

    // Request-level fallback staleness_window_cursors gives StaleFallback gain=2.0 too
    let wf = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({
                "focus": ["https://example.org/pck3#Hub"],
                "cursor": 25,
                "staleness_weight": 2.0,
                "staleness_window_cursors": 5,
                "budget": { "max_dormant_nodes": 5 }
            }),
        ))
        .unwrap();
    assert_eq!(wf.status, 200);
    let fb = wf.body["dormant_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["iri"] == "https://example.org/pck3#StaleFallback")
        .expect("StaleFallback present");
    assert_eq!(fb["staleness_gain"], 2.0);
}

// 覆盖:§causal-execution#RENA-CE-L2-07 PCK-INT-004 (T-10)
#[test]
fn pck_int_004_obligation_sla_hot_load_virtual_clock_and_reclassify_commit() {
    let pack_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/build-with-packs/obligation-sla.ttl");
    let pack_ttl = std::fs::read_to_string(&pack_path).expect("read obligation-sla.ttl");

    let plugin = LivingOntologyPlugin::open_memory().expect("open plugin");
    let put = plugin
        .handle(make_req(
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[("expected_epoch", "0")],
            &[],
            json!({ "payload": pack_ttl, "format": "turtle", "authority_mode": "rena" }),
        ))
        .expect("put obligation-sla");
    assert_eq!(put.status, 200, "put={}", put.body);

    // Lossless TriG 1.2 export roundtrip
    let export = plugin
        .handle(make_req(
            OP_SCHEMA_GET,
            HttpVerb::Get,
            "schema",
            &[("format", "trig")],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(export.status, 200);
    let trig_str = export.body["content"].as_str().expect("trig content");
    assert!(trig_str.contains("ObligationRuleSet"));
    let exported_quads: Vec<_> = TriGStarParser
        .parse(trig_str.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("exported TriG must parse cleanly");
    assert!(!exported_quads.is_empty());

    let seed = plugin
        .handle(make_req(
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[("if-match", "1")],
            json!({
                "ref": "canonical",
                "sparql_update": r#"
PREFIX rdf:    <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX rdfs:   <http://www.w3.org/2000/01/rdf-schema#>
PREFIX xsd:    <http://www.w3.org/2001/XMLSchema#>
PREFIX rmeta:  <https://rena.xingdongweitu.com/meta#>
PREFIX roblig: <https://rena.xingdongweitu.com/packs/obligation-sla#>
PREFIX sc:     <https://example.org/supply-chain#>
INSERT DATA {
  sc:EastWarehouseOps a rmeta:Perspective .
  sc:Po2026_09 a roblig:Obligation ;
      roblig:obligor sc:PrimaryVendorA ;
      roblig:beneficiary sc:EastWarehouseOps ;
      roblig:triggerAssertion sc:Batch204Order ;
      roblig:openedAtCursor "10"^^xsd:nonNegativeInteger ;
      roblig:stalenessWindow "6"^^xsd:nonNegativeInteger ;
      roblig:dueAtCursor "20"^^xsd:nonNegativeInteger ;
      sc:etaStatus "ON_TIME" .
  _:b_east a rmeta:Belief ;
      rdf:reifies <<( sc:Po2026_09 sc:etaStatus "ON_TIME" )>> ;
      rmeta:holder sc:EastWarehouseOps ;
      rmeta:truthValue rmeta:True ;
      rmeta:validFrom "10"^^xsd:nonNegativeInteger .
}
"#
            }),
        ))
        .unwrap();
    assert_eq!(seed.status, 200, "seed={}", seed.body);
    let gen1 = seed.body["state_generation"].as_u64().unwrap();

    // At cursor=15: PendingObligation fires; Stale (10+6=16) and Breached (20) do NOT
    let awk15 = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({ "focus": ["https://example.org/supply-chain#EastWarehouseOps"], "cursor": 15 }),
        ))
        .unwrap();
    assert_eq!(awk15.status, 200);
    let sig15 = serde_json::to_string(&awk15.body["signal_facets"]).unwrap();
    assert!(sig15.contains("PendingObligation"), "sig15={sig15}");
    assert!(!sig15.contains("StaleObligation"), "sig15={sig15}");
    assert!(!sig15.contains("BreachedObligation"), "sig15={sig15}");

    // At cursor=25: virtual <urn:rena:lo:clock> rmeta:cursor drives Stale & Breached signals (read-only)
    let awk25 = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({
                "focus": ["https://example.org/supply-chain#EastWarehouseOps"],
                "cursor": 25,
                "staleness_weight": 1.5,
                "staleness_window_cursors": 8,
                "budget": { "max_dormant_nodes": 10 }
            }),
        ))
        .unwrap();
    assert_eq!(awk25.status, 200);
    let sig25 = serde_json::to_string(&awk25.body["signal_facets"]).unwrap();
    assert!(sig25.contains("PendingObligation"), "sig25={sig25}");
    assert!(sig25.contains("StaleObligation"), "sig25={sig25}");
    assert!(sig25.contains("BreachedObligation"), "sig25={sig25}");

    // At cursor=100: numeric (NOT lexicographic "100" < "20") comparison still fires Stale & Breached
    let awk100 = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({
                "focus": ["https://example.org/supply-chain#EastWarehouseOps"],
                "cursor": 100
            }),
        ))
        .unwrap();
    assert_eq!(awk100.status, 200);
    let sig100 = serde_json::to_string(&awk100.body["signal_facets"]).unwrap();
    assert!(sig100.contains("StaleObligation"), "sig100={sig100}");
    assert!(sig100.contains("BreachedObligation"), "sig100={sig100}");

    // Atomic reclassify_assertions_to_belief (twice to prove commit_firewall does not self-block on LO_SYS_RECLASSIFY_TX_ID)
    let rc1 = plugin
        .handle(make_req(
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[("if-match", &gen1.to_string())],
            json!({
                "ref": "canonical",
                "reclassify_assertions_to_belief": [{
                    "retract_triple": {
                        "s": { "kind": "iri", "value": "https://example.org/supply-chain#Po2026_09" },
                        "p": "https://example.org/supply-chain#etaStatus",
                        "o": { "kind": "literal", "lexical": "ON_TIME" }
                    },
                    "replacement_triple": {
                        "s": { "kind": "iri", "value": "https://example.org/supply-chain#Po2026_09" },
                        "p": "https://example.org/supply-chain#etaStatus",
                        "o": { "kind": "literal", "lexical": "DELAYED" }
                    },
                    "cursor": 26,
                    "belief_holders": ["https://example.org/supply-chain#EastWarehouseOps"],
                    "valid_from_cursor": 10
                }]
            }),
        ))
        .unwrap();
    assert_eq!(rc1.status, 200, "rc1={}", rc1.body);
    assert_eq!(rc1.body["committed"], true);
    assert_eq!(rc1.body["retracted_count"], 1);
    assert_eq!(rc1.body["belief_records_added"], 1);
    let gen2 = rc1.body["state_generation"].as_u64().unwrap();

    let rc2 = plugin
        .handle(make_req(
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[("if-match", &gen2.to_string())],
            json!({
                "ref": "canonical",
                "reclassify_assertions_to_belief": [{
                    "retract_triple": {
                        "s": { "kind": "iri", "value": "https://example.org/supply-chain#Po2026_09" },
                        "p": "https://example.org/supply-chain#etaStatus",
                        "o": { "kind": "literal", "lexical": "DELAYED" }
                    },
                    "replacement_triple": {
                        "s": { "kind": "iri", "value": "https://example.org/supply-chain#Po2026_09" },
                        "p": "https://example.org/supply-chain#etaStatus",
                        "o": { "kind": "literal", "lexical": "REROUTED" }
                    },
                    "cursor": 27,
                    "belief_holders": ["https://example.org/supply-chain#EastWarehouseOps"],
                    "valid_from_cursor": 26
                }]
            }),
        ))
        .unwrap();
    assert_eq!(
        rc2.status, 200,
        "second reclassify must not self-block: {}",
        rc2.body
    );

    let feed = plugin
        .handle(make_req(
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[("since", "0")],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(feed.status, 200);
    let has_rc = feed.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event_kind"] == "assertions_reclassified");
    assert!(
        has_rc,
        "feed missing assertions_reclassified: {}",
        feed.body
    );
}
