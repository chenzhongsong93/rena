// 覆盖:§causal-execution#RENA-CE-L2-03, RENA-CE-L2-04 & §dataset-service#RENA-DATASET-LO-MUS-01

use rena_lo_spi::explorer::EXPLORER_PROTOCOL_V1;
use rena_plugin_lo::spec::{
    OP_BOTTLENECK_POST, OP_EXPLORER_SIMULATE, OP_MCP_BOTTLENECK, OP_MCP_EXPLORER_SIMULATE,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, McpProfile, PluginCaller, PluginRequest,
    RequestTransport,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn make_req(
    op_id: &str,
    resource: &str,
    path: &str,
    body: Value,
    transport: RequestTransport,
) -> PluginRequest {
    PluginRequest {
        group: "lo".into(),
        version: "v1".into(),
        resource: resource.into(),
        operation_id: op_id.into(),
        http_method: HttpVerb::Post,
        path: path.into(),
        dataset: Some("default".into()),
        path_params: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body,
        caller: PluginCaller {
            authenticated: true,
            principal_kind: CallerPrincipalKind::AutonomousAgent,
            user: Some("agent-sc".into()),
            tenant: Some("default".into()),
            ..Default::default()
        },
        transport,
        request_id: Some("wp3-plugin-test".into()),
        headers: BTreeMap::new(),
    }
}

#[test]
fn wp3_http_and_mcp_bottleneck_and_explorer_simulate_contracts() {
    let plugin = LivingOntologyPlugin::open_memory().expect("boot lo plugin");
    assert_eq!(plugin.resources().len(), 14);
    let tools = plugin.mcp_tools();
    assert_eq!(tools.len(), 14);
    for name in ["lo_bottleneck", "lo_explorer_simulate"] {
        let t = tools
            .iter()
            .find(|t| t.spec.name == name)
            .expect("mcp tool registered");
        assert_eq!(t.min_profile, McpProfile::Agent);
    }

    // 1. POST /lo/bottleneck
    let b_resp = plugin
        .handle(make_req(
            OP_BOTTLENECK_POST,
            "bottleneck",
            "/bottleneck",
            json!({
                "ref": "canonical",
                "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100",
                "candidate_constraints": [
                    {
                        "constraint_id": "cap",
                        "entity_iri": "https://example.org/sc#WhEast",
                        "property_iri": "https://example.org/sc#singleSupplierCap",
                        "bound_expr": "<= 40",
                        "rigidity": "relaxable_transition_mechanism"
                    }
                ]
            }),
            RequestTransport::Http,
        ))
        .expect("bottleneck response");
    assert_eq!(b_resp.status, 200);
    assert_eq!(b_resp.body["protocol"], EXPLORER_PROTOCOL_V1);

    // 2. POST /lo/explorer:simulate with bad protocol -> 400 + RFC 6901 pointer "/protocol"
    let bad = plugin
        .handle(make_req(
            OP_EXPLORER_SIMULATE,
            "explorer",
            "/explorer:simulate",
            json!({
                "protocol": "invalid/0",
                "proposal_id": "p1",
                "target_ref": { "kind": "canonical" },
                "base_cursor": 0,
                "base_epoch": 0,
                "change_slot": "D0",
                "effective_cursor": 0
            }),
            RequestTransport::Http,
        ))
        .expect("bad protocol handled");
    assert_eq!(bad.status, 400);
    assert_eq!(bad.body["error"]["code"], "unsupported_explorer_protocol");
    assert_eq!(bad.body["error"]["details"]["pointer"], "/protocol");

    // 3. MCP lo_bottleneck & lo_explorer_simulate callable under Agent profile
    let mb = plugin
        .handle(make_req(
            OP_MCP_BOTTLENECK,
            "bottleneck",
            "/mcp",
            json!({
                "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100"
            }),
            RequestTransport::Mcp,
        ))
        .expect("mcp bottleneck");
    assert_eq!(mb.status, 200);
    assert_eq!(mb.body["protocol"], EXPLORER_PROTOCOL_V1);

    let ms = plugin
        .handle(make_req(
            OP_MCP_EXPLORER_SIMULATE,
            "explorer",
            "/mcp",
            json!({
                "protocol": EXPLORER_PROTOCOL_V1,
                "proposal_id": "p_ok",
                "target_ref": { "kind": "canonical" },
                "base_cursor": 0,
                "base_epoch": 0,
                "change_slot": "D1",
                "distinguishing_expectations": ["stock recovers"],
                "effective_cursor": 0
            }),
            RequestTransport::Mcp,
        ))
        .expect("mcp simulate");
    assert_eq!(ms.status, 200);
    assert_eq!(ms.body["canonical_or_branch_mutated"], false);
}

#[test]
fn exp_plg_010_json_invariant_roundtrip_ablate_pointers_and_404_isomorphism() {
    let plugin = LivingOntologyPlugin::open_memory().expect("boot lo plugin");
    let tools = plugin.mcp_tools();
    let sim_tool = tools
        .iter()
        .find(|t| t.spec.name == "lo_explorer_simulate")
        .unwrap();
    let req_fields = sim_tool.spec.input_schema["required"].as_array().unwrap();
    assert!(
        req_fields.iter().any(|v| v == "target_ref"),
        "MCP lo_explorer_simulate must require target_ref: {req_fields:?}"
    );
    assert_eq!(sim_tool.spec.input_schema["additionalProperties"], false);

    // 1. 三类 InvariantCertificateSpec 经真实 HTTP JSON 编解码往返（验证无 tuple map key 崩溃）
    for cert_json in [
        json!({
            "invariant_kind": "linear_conservation_upper_trap",
            "certificate_id": "lin_json",
            "weighted_stocks": [
                {
                    "entity_iri": "https://example.org/sc#WhEast",
                    "property_iri": "https://example.org/sc#inventoryStock",
                    "weight_micros": 1000000
                }
            ],
            "upper_bound_micros": 10000000
        }),
        json!({
            "invariant_kind": "monotone_predicate_trap",
            "certificate_id": "mono_json",
            "forbidden_predicates": [[null, "https://example.org/sc#clearance"]],
            "locked_predicates": []
        }),
        json!({
            "invariant_kind": "finite_quotient_closure_trap",
            "certificate_id": "fq_json",
            "projected_properties": [["https://example.org/sc#WhEast", "https://example.org/sc#status"]],
            "closed_abstract_states": [["closed"]]
        }),
    ] {
        let resp = plugin
            .handle(make_req(
                OP_BOTTLENECK_POST,
                "bottleneck",
                "/bottleneck",
                json!({
                    "ref": "canonical",
                    "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100",
                    "inductive_invariant": cert_json
                }),
                RequestTransport::Http,
            ))
            .expect("json roundtrip must not fail with 400");
        assert_eq!(resp.status, 200, "unexpected status: {:?}", resp.body);
    }

    // 2. ?ablate=shacl 在两个端点均返 400
    let mut ab_req = make_req(
        OP_BOTTLENECK_POST,
        "bottleneck",
        "/bottleneck",
        json!({ "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100" }),
        RequestTransport::Http,
    );
    ab_req.query_params.insert("ablate".into(), "shacl".into());
    assert_eq!(plugin.handle(ab_req).unwrap().status, 400);

    // 3. epoch_conflict -> 409 + lowercase code + details.pointer == "/base_epoch"
    let ep_err = plugin
        .handle(make_req(
            OP_EXPLORER_SIMULATE,
            "explorer",
            "/explorer:simulate",
            json!({
                "protocol": EXPLORER_PROTOCOL_V1,
                "proposal_id": "p_ep",
                "ref": "canonical",
                "base_cursor": 0,
                "base_epoch": 99,
                "change_slot": "D0",
                "effective_cursor": 0
            }),
            RequestTransport::Http,
        ))
        .unwrap();
    assert_eq!(ep_err.status, 409);
    assert_eq!(ep_err.body["error"]["code"], "epoch_conflict");
    assert_eq!(ep_err.body["error"]["details"]["pointer"], "/base_epoch");

    // 4. candidate_schema_patch_trig 触发防火墙 -> pointer == "/candidate_schema_patch_trig"
    let fw_err = plugin
        .handle(make_req(
            OP_EXPLORER_SIMULATE,
            "explorer",
            "/explorer:simulate",
            json!({
                "protocol": EXPLORER_PROTOCOL_V1,
                "proposal_id": "p_fw",
                "target_ref": "canonical",
                "base_cursor": 0,
                "base_epoch": 0,
                "change_slot": "D2_trans",
                "candidate_schema_patch_trig": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/sc#> .\n<https://rena.xingdongweitu.com/meta#worldTruth> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> ex:p .",
                "distinguishing_expectations": ["x"],
                "effective_cursor": 0
            }),
            RequestTransport::Http,
        ))
        .unwrap();
    assert_eq!(fw_err.status, 422);
    assert_eq!(
        fw_err.body["error"]["details"]["pointer"],
        "/candidate_schema_patch_trig"
    );

    // 5. 两个不存在/不可见分支返回逐字节同构 404 JSON
    let nf_a = plugin
        .handle(make_req(
            OP_BOTTLENECK_POST,
            "bottleneck",
            "/bottleneck",
            json!({
                "ref": "branch:non-existent-a",
                "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100"
            }),
            RequestTransport::Http,
        ))
        .unwrap();
    let nf_b = plugin
        .handle(make_req(
            OP_BOTTLENECK_POST,
            "bottleneck",
            "/bottleneck",
            json!({
                "ref": "branch:secret-b",
                "goal_expr": "https://example.org/sc#WhEast.https://example.org/sc#inventoryStock >= 100"
            }),
            RequestTransport::Http,
        ))
        .unwrap();
    assert_eq!(nf_a.status, 404);
    assert_eq!(nf_a.body, nf_b.body);
    assert_eq!(nf_a.body["error"]["code"], "not_found");
    assert_eq!(nf_a.body["error"]["details"]["pointer"], "/ref");
}
