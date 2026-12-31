// 覆盖:§causal-execution#RENA-CE-L2-02 EVO-L1-006 (T-03, T-04)

use rena_plugin_lo::spec::{OP_EVOLVE_POST, OP_MCP_EVOLVE, OP_REFS_FORK, OP_SOLVERS_LIST};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, PluginCaller, PluginRequest,
    RequestTransport,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn lo_req(
    op_id: &str,
    method: HttpVerb,
    path: &str,
    body: Value,
    caller: PluginCaller,
    transport: RequestTransport,
) -> PluginRequest {
    PluginRequest {
        group: "lo".into(),
        version: "v1".into(),
        resource: if op_id == OP_SOLVERS_LIST {
            "solvers".into()
        } else if op_id == OP_REFS_FORK {
            "refs".into()
        } else {
            "evolve".into()
        },
        operation_id: op_id.into(),
        http_method: method,
        path: path.into(),
        dataset: Some("default".into()),
        path_params: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body,
        caller,
        transport,
        request_id: Some("evo-l1-006".into()),
        headers: BTreeMap::new(),
    }
}

fn agent_caller() -> PluginCaller {
    PluginCaller {
        authenticated: true,
        principal_kind: CallerPrincipalKind::AutonomousAgent,
        user: Some("agent-01".into()),
        tenant: Some("default".into()),
        ..Default::default()
    }
}

#[test]
fn evo_l1_006_solvers_evolve_dry_run_idempotency_auth_and_ambiguous_tiebreak() {
    let plugin = LivingOntologyPlugin::open_memory().expect("boot lo plugin");

    // 1. GET /lo/solvers returns 3 deterministic solvers.
    let solvers = plugin
        .handle(lo_req(
            OP_SOLVERS_LIST,
            HttpVerb::Get,
            "/solvers",
            json!({}),
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("solvers ok");
    assert_eq!(solvers.status, 200);
    assert_eq!(solvers.body["solvers"].as_array().unwrap().len(), 3);

    // 2. Fork a TTL branch (Mode U default allows non-persistent branches) for evolve commits.
    let mut fork = lo_req(
        OP_REFS_FORK,
        HttpVerb::Post,
        "/refs/canonical:fork",
        json!({ "kind": "branch", "name": "sc-main", "persistent": false, "ttl_ms": 60000 }),
        PluginCaller::default(),
        RequestTransport::Http,
    );
    fork.path_params.insert("ref".into(), "canonical".into());
    let fresp = plugin.handle(fork).expect("fork ok");
    assert_eq!(fresp.status, 200);

    // 3. AutonomousAgent committing directly to canonical MUST get 403 forbidden_canonical_write.
    let deny = plugin
        .handle(lo_req(
            OP_EVOLVE_POST,
            HttpVerb::Post,
            "/evolve",
            json!({
                "ref": "canonical",
                "dry_run": false,
                "horizon": { "advance_sim_time": 0.0, "ode_solver_id": "rena.solver.discrete_event.v1" }
            }),
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("handled");
    assert_eq!(deny.status, 403);
    assert_eq!(deny.body["error"]["code"], "forbidden_canonical_write");

    // 4. dry_run=true produces no ETag / committed=false.
    let dry = plugin
        .handle(lo_req(
            OP_EVOLVE_POST,
            HttpVerb::Post,
            "/evolve",
            json!({
                "ref": "branch:sc-main",
                "dry_run": true,
                "horizon": { "advance_sim_time": 1.0, "ode_solver_id": "rena.solver.discrete_event.v1" }
            }),
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("dry run ok");
    assert_eq!(dry.status, 200);
    assert_eq!(dry.body["committed"], false);
    assert!(!dry.headers.contains_key("etag"));

    // 5. Commit with idempotency_key returns ETag; exact replay matches; changed payload yields 409.
    let commit_body = json!({
        "ref": "branch:sc-main",
        "dry_run": false,
        "idempotency_key": "idem-evo-1",
        "horizon": { "advance_sim_time": 1.0, "ode_solver_id": "rena.solver.discrete_event.v1" }
    });
    let c1 = plugin
        .handle(lo_req(
            OP_EVOLVE_POST,
            HttpVerb::Post,
            "/evolve",
            commit_body.clone(),
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("commit ok");
    assert_eq!(c1.status, 200);
    assert_eq!(c1.body["committed"], true);
    assert!(c1.headers.contains_key("etag"));

    let c_replay = plugin
        .handle(lo_req(
            OP_EVOLVE_POST,
            HttpVerb::Post,
            "/evolve",
            commit_body,
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("replay ok");
    assert_eq!(c_replay.status, 200);
    assert_eq!(
        c_replay.body["state_generation"],
        c1.body["state_generation"]
    );

    let c_mismatch = plugin
        .handle(lo_req(
            OP_EVOLVE_POST,
            HttpVerb::Post,
            "/evolve",
            json!({
                "ref": "branch:sc-main",
                "dry_run": false,
                "idempotency_key": "idem-evo-1",
                "horizon": { "advance_sim_time": 2.0, "ode_solver_id": "rena.solver.discrete_event.v1" }
            }),
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("mismatch handled");
    assert_eq!(c_mismatch.status, 409);
    assert_eq!(
        c_mismatch.body["error"]["code"],
        "idempotency_payload_mismatch"
    );

    // 6. FailOnAmbiguousSimultaneous rejects opposing same-priority stock events at t=0 with 409.
    let amb = plugin
        .handle(lo_req(
            OP_EVOLVE_POST,
            HttpVerb::Post,
            "/evolve",
            json!({
                "ref": "branch:sc-main",
                "dry_run": false,
                "schedule_events": [
                    {
                        "event_id": "add-10",
                        "due_sim_time": 1.0,
                        "priority": 5,
                        "payload": {
                            "op": "adjust_scalar_stock",
                            "entity_iri": "https://example.org/sc#W1",
                            "property_iri": "https://example.org/sc#stock",
                            "delta": 10.0
                        }
                    },
                    {
                        "event_id": "sub-10",
                        "due_sim_time": 1.0,
                        "priority": 5,
                        "payload": {
                            "op": "adjust_scalar_stock",
                            "entity_iri": "https://example.org/sc#W1",
                            "property_iri": "https://example.org/sc#stock",
                            "delta": -10.0
                        }
                    }
                ],
                "horizon": {
                    "advance_sim_time": 0.0,
                    "ode_solver_id": "rena.solver.discrete_event.v1",
                    "tie_break": "fail_on_ambiguous_simultaneous"
                }
            }),
            agent_caller(),
            RequestTransport::Http,
        ))
        .expect("amb handled");
    assert_eq!(amb.status, 409);
    assert_eq!(amb.body["error"]["code"], "ambiguous_simultaneous_events");

    // 7. MCP lo_evolve list_solvers works under AutonomousAgent profile.
    let mcp_list = plugin
        .handle(lo_req(
            OP_MCP_EVOLVE,
            HttpVerb::Post,
            "/mcp",
            json!({ "action": "list_solvers" }),
            agent_caller(),
            RequestTransport::Mcp,
        ))
        .expect("mcp list_solvers ok");
    assert_eq!(mcp_list.status, 200);
    assert_eq!(mcp_list.body["solvers"].as_array().unwrap().len(), 3);
}
