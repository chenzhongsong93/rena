use rena_plugin_lo::mcp_tools::lo_mcp_tools;
use rena_plugin_lo::spec::{
    OP_AWAKEN_POST, OP_COMMIT_POST, OP_REFS_FORK, OP_REFS_MERGE, OP_REFS_PROMOTE,
    OP_REFS_RECONCILE, OP_REFS_SPARQL, OP_RIPPLE_POST, OP_SCHEMA_GET, OP_SCHEMA_PATCH,
    OP_SCHEMA_PUT,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, McpProfile, PluginCaller, PluginRequest,
    RenaPlugin, RequestTransport,
};
use serde_json::json;
use std::collections::BTreeMap;

fn make_req(
    op_id: &str,
    method: HttpVerb,
    resource: &str,
    query: &[(&str, &str)],
    body: serde_json::Value,
    caller: PluginCaller,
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
        caller,
        transport: RequestTransport::Http,
        request_id: None,
        headers: BTreeMap::new(),
    }
}

#[test]
fn lo_plugin_schema_error_codes_and_ablation_auth_guard() {
    let plugin = LivingOntologyPlugin::open_memory().expect("boot self-check passes");
    assert_eq!(plugin.manifest().id, "rena.lo.v1");
    assert!(plugin.health().is_ready());
    assert_eq!(plugin.resources().len(), 14);
    assert_eq!(plugin.mcp_tools().len(), 14);

    let admin = PluginCaller {
        tenant: Some("default".into()),
        user: Some("admin".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::SystemAdmin,
        ..Default::default()
    };

    // 1. 尝试篡改 rmeta: 只读词表 -> 403 RMETA_VOCAB_READONLY
    let bad_rmeta = make_req(
        OP_SCHEMA_PUT,
        HttpVerb::Put,
        "schema",
        &[],
        json!({
            "raw": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\nrmeta:Perspective a <https://example.org/Hacked> .",
            "content_type": "text/turtle"
        }),
        admin.clone(),
    );
    let resp = plugin.handle(bad_rmeta).expect("handled");
    assert_eq!(resp.status, 403);
    assert_eq!(resp.body["error"]["code"], "RMETA_VOCAB_READONLY");

    // 2. 合法发布 + 过期 expected_epoch 冲突返 409
    let ok_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix ex:    <https://example.org/p#> .
ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:Ref rdf:reifies <<( ex:Agent rdfs:subClassOf rmeta:Perspective )>> .
"#;
    let put_ok = make_req(
        OP_SCHEMA_PUT,
        HttpVerb::Put,
        "schema",
        &[("expected_epoch", "0")],
        json!({ "raw": ok_ttl, "content_type": "text/turtle" }),
        admin.clone(),
    );
    let resp = plugin.handle(put_ok).expect("put ok");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body["epoch"], 1);

    let patch_conflict = make_req(
        OP_SCHEMA_PATCH,
        HttpVerb::Patch,
        "schema",
        &[("expected_epoch", "0")],
        json!({ "raw": ok_ttl, "content_type": "text/turtle" }),
        admin.clone(),
    );
    let resp = plugin.handle(patch_conflict).expect("conflict");
    assert_eq!(resp.status, 409);
    assert_eq!(resp.body["error"]["code"], "EPOCH_CONFLICT");

    // 3. 含 TripleTerm 请求 format=jsonld -> 406 NOT_ACCEPTABLE
    let get_jsonld = make_req(
        OP_SCHEMA_GET,
        HttpVerb::Get,
        "schema",
        &[("format", "jsonld")],
        serde_json::Value::Null,
        admin.clone(),
    );
    let resp = plugin.handle(get_jsonld).expect("406");
    assert_eq!(resp.status, 406);
    assert_eq!(resp.body["error"]["code"], "NOT_ACCEPTABLE");

    // 4. AutonomousAgent 试图开启 disable_epistemic_mask -> 403 FORBIDDEN
    let agent = PluginCaller {
        tenant: Some("default".into()),
        user: Some("bot".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::AutonomousAgent,
        ..Default::default()
    };
    let forbidden_ablate = make_req(
        OP_AWAKEN_POST,
        HttpVerb::Post,
        "awaken",
        &[],
        json!({
            "focus": ["https://example.org/p#A"],
            "ablate": { "disable_epistemic_mask": true }
        }),
        agent,
    );
    let resp = plugin.handle(forbidden_ablate).expect("403");
    assert_eq!(resp.status, 403);
    assert_eq!(resp.body["error"]["code"], "FORBIDDEN");

    // 5. 写操作传 ablate -> 400 带 RFC 6901 json_pointer + error_code + expected (`T-14`)
    let bad_write = make_req(
        OP_SCHEMA_PUT,
        HttpVerb::Put,
        "schema",
        &[("expected_epoch", "1")],
        json!({
            "raw": ok_ttl,
            "content_type": "text/turtle",
            "ablate": true
        }),
        admin,
    );
    let resp = plugin.handle(bad_write).expect("400");
    assert_eq!(resp.status, 400);
    assert_eq!(resp.body["error"]["code"], "ABLATE_FORBIDDEN_ON_MUTATION");
    assert_eq!(resp.body["error"]["details"]["json_pointer"], "/ablate");
    assert_eq!(resp.body["error"]["details"]["pointer"], "/ablate");
    assert_eq!(
        resp.body["error"]["details"]["error_code"],
        "ABLATE_FORBIDDEN_ON_MUTATION"
    );
    assert_eq!(
        resp.body["error"]["details"]["expected"],
        "omit ablate parameter"
    );
}

#[test]
fn h5_authenticated_agent_scoping_canonical_denial_and_mcp_profile_tightening() {
    let plugin = LivingOntologyPlugin::open_memory().expect("open_memory");
    let admin = PluginCaller {
        tenant: Some("default".into()),
        user: Some("admin".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::SystemAdmin,
        ..Default::default()
    };
    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex:    <https://example.org/p#> .
ex:Agent rdfs:subClassOf rmeta:Perspective .
"#;
    assert_eq!(
        plugin
            .handle(make_req(
                OP_SCHEMA_PUT,
                HttpVerb::Put,
                "schema",
                &[],
                json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }),
                admin,
            ))
            .unwrap()
            .status,
        200
    );

    let agent = PluginCaller {
        tenant: Some("default".into()),
        user: Some("bot".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::AutonomousAgent,
        ..Default::default()
    };

    // 1. Authenticated AutonomousAgent omitting caller_scope_actor -> 403 FORBIDDEN on /awaken and /ripple
    for (op, res, body) in [
        (
            OP_AWAKEN_POST,
            "awaken",
            json!({ "focus": ["https://example.org/p#Alice"] }),
        ),
        (
            OP_RIPPLE_POST,
            "ripple",
            json!({ "candidates": [{ "id": "c1", "adds_rdf": "" }] }),
        ),
    ] {
        let r = plugin
            .handle(make_req(op, HttpVerb::Post, res, &[], body, agent.clone()))
            .unwrap();
        assert_eq!(r.status, 403, "op={op} body={}", r.body);
        assert_eq!(r.body["error"]["code"], "FORBIDDEN");
    }

    // With caller_scope_actor -> 200 OK (scoped, no epistemic_gaps)
    let scoped = plugin
        .handle(make_req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            json!({ "focus": ["https://example.org/p#Alice"], "caller_scope_actor": "https://example.org/p#Alice" }),
            agent.clone(),
        ))
        .unwrap();
    assert_eq!(scoped.status, 200, "scoped={}", scoped.body);
    assert!(scoped.body["epistemic_gaps"].as_array().unwrap().is_empty());

    // 2. Authenticated AutonomousAgent can fork a sandbox branch `b1`, but is forbidden from mutating Canonical on all write routes
    let mut fork_req = make_req(
        OP_REFS_FORK,
        HttpVerb::Post,
        "refs/canonical:fork",
        &[],
        json!({ "kind": "branch", "name": "b1" }),
        agent.clone(),
    );
    fork_req
        .path_params
        .insert("ref".into(), "canonical".into());
    assert_eq!(plugin.handle(fork_req).unwrap().status, 200);
    for (op, res, pp, body) in [
        (
            OP_COMMIT_POST,
            "commit",
            vec![],
            json!({ "ref": "canonical", "adds": [] }),
        ),
        (
            OP_REFS_MERGE,
            "refs/b1:merge",
            vec![("ref", "b1")],
            json!({ "target_ref": "canonical" }),
        ),
        (
            OP_REFS_PROMOTE,
            "refs/b1:promote",
            vec![("ref", "b1")],
            json!({}),
        ),
        (
            OP_REFS_SPARQL,
            "refs/canonical/sparql",
            vec![("ref", "canonical")],
            json!({ "update": "INSERT DATA {}" }),
        ),
        (
            OP_REFS_RECONCILE,
            "refs/canonical:reconcile",
            vec![],
            json!({ "cursor_watermark": 0 }),
        ),
    ] {
        let mut r_req = make_req(op, HttpVerb::Post, res, &[], body, agent.clone());
        r_req.path_params = pp.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        let r = plugin.handle(r_req).unwrap();
        assert_eq!(r.status, 403, "op={op} body={}", r.body);
        assert_eq!(r.body["error"]["code"], "FORBIDDEN");
    }

    // 3. MCP tool profile tightening & complete input_schema properties
    let tools = lo_mcp_tools();
    let find_tool = |name: &str| tools.iter().find(|t| t.spec.name == name).unwrap();
    for name in ["lo_commit", "lo_reconcile"] {
        assert_eq!(find_tool(name).min_profile, McpProfile::Author, "{name}");
    }
    let refs = find_tool("lo_refs");
    for act in ["delete", "merge", "revert", "promote", "sparql"] {
        assert_eq!(
            refs.required_profile_for_action(Some(act)),
            McpProfile::Author,
            "lo_refs.{act}"
        );
    }
    assert_eq!(
        refs.required_profile_for_action(Some("list")),
        McpProfile::Agent
    );
    assert_eq!(
        refs.required_profile_for_action(Some("fork")),
        McpProfile::Agent
    );
    for prop in ["facets", "rank_by", "factored_hypotheses"] {
        assert!(
            find_tool("lo_awaken").spec.input_schema["properties"][prop].is_object(),
            "lo_awaken.{prop}"
        );
    }
    assert!(
        find_tool("lo_ripple").spec.input_schema["properties"]["factored_hypotheses"].is_object()
    );
    for prop in [
        "adds_rdf",
        "deletes_rdf",
        "expected_generation",
        "reclassify_assertions_to_belief",
    ] {
        assert!(
            find_tool("lo_commit").spec.input_schema["properties"][prop].is_object(),
            "lo_commit.{prop}"
        );
    }
    assert!(find_tool("lo_awaken").spec.input_schema["properties"]["staleness_weight"].is_object());
    assert!(tools.iter().all(|t| t.spec.name != "lo_retcon"));
}
