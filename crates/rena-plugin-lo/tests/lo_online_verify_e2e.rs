use rena_plugin_lo::spec::{
    OP_COMMIT_POST, OP_MCP_RIPPLE, OP_MCP_VERIFY, OP_REFS_FORK, OP_REFS_MERGE, OP_REFS_PROMOTE,
    OP_REFS_SPARQL, OP_RIPPLE_POST, OP_SCHEMA_PUT, OP_VERIFY_POST,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, PluginCaller, PluginRequest,
    RequestTransport,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn admin_caller() -> PluginCaller {
    PluginCaller {
        tenant: Some("default".into()),
        user: Some("admin".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::SystemAdmin,
        ..Default::default()
    }
}

fn post_req(op_id: &str, resource: &str, body: Value) -> PluginRequest {
    PluginRequest {
        operation_id: op_id.into(),
        group: "lo".into(),
        version: "v1".into(),
        resource: resource.into(),
        dataset: Some("default".into()),
        http_method: HttpVerb::Post,
        path: format!("/v1/api/lo/v1/datasets/default/{resource}"),
        path_params: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body,
        caller: admin_caller(),
        transport: RequestTransport::Http,
        request_id: None,
        headers: BTreeMap::new(),
    }
}

fn mcp_req(op_id: &str, body: Value) -> PluginRequest {
    PluginRequest {
        operation_id: op_id.into(),
        group: "lo".into(),
        version: "v1".into(),
        resource: "mcp".into(),
        dataset: Some("default".into()),
        http_method: HttpVerb::Post,
        path: "/v1/mcp".into(),
        path_params: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body,
        caller: admin_caller(),
        transport: RequestTransport::Mcp,
        request_id: None,
        headers: BTreeMap::new(),
    }
}

fn setup_plugin_with_schema() -> LivingOntologyPlugin<rena_storage::MemoryDataset> {
    let plugin = LivingOntologyPlugin::open_memory().expect("open_memory");
    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/lo#> .

ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:ChannelA rdfs:subClassOf rmeta:Perspective ;
    rmeta:maxFanout 8 ;
    rmeta:bridgeable true .
ex:SignalA rdfs:subPropertyOf rmeta:signal ;
    rmeta:salience "0.8"^^xsd:decimal .
ex:Ruleset1 a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/lo#>\n" .
ex:SignalRule a rmeta:Rule ;
    rmeta:inRuleSet ex:Ruleset1 ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?s ex:SignalA "true" } WHERE { ?s ex:status "ok" . }
""" .
"#;
    let put = PluginRequest {
        http_method: HttpVerb::Put,
        ..post_req(
            OP_SCHEMA_PUT,
            "schema",
            json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }),
        )
    };
    let resp = plugin.handle(put).expect("put schema");
    assert_eq!(resp.status, 200, "schema put failed: {:?}", resp.body);
    plugin
}

fn frozen_challenge_set_json() -> Value {
    let challenge_id = "ch_plugin_e2e";
    let agent_id = "opp_a";
    let histories = vec![
        json!({
            "history_id": "h_left",
            "hidden_world_id": "world_left",
            "decision_time": 5,
            "agent_id": agent_id,
            "observations": [{ "time": 2, "facts": { "patrol": "north" } }],
            "retained_memory": {},
            "own_past_actions": [],
            "notifications": [],
            "common_knowledge": { "default_post": "alpha" },
            "available_actions": ["left", "right"]
        }),
        json!({
            "history_id": "h_right",
            "hidden_world_id": "world_right",
            "decision_time": 5,
            "agent_id": agent_id,
            "observations": [{ "time": 2, "facts": { "patrol": "north" } }],
            "retained_memory": {},
            "own_past_actions": [],
            "notifications": [],
            "common_knowledge": { "default_post": "alpha" },
            "available_actions": ["left", "right"]
        }),
    ];
    let serialized = serde_json::to_vec(&(challenge_id, agent_id, &histories)).unwrap();
    let digest = format!("{:x}", Sha256::digest(&serialized));
    json!({
        "challenge_id": challenge_id,
        "agent_id": agent_id,
        "histories": histories,
        "digest_sha256": digest,
    })
}

#[test]
fn plugin_online_verify_endpoints_mcp_and_ablate_guard() {
    let plugin = setup_plugin_with_schema();
    assert!(plugin.resources().iter().any(|r| r.name == "verify"));
    assert!(plugin
        .mcp_tools()
        .iter()
        .any(|t| t.spec.name == "lo_verify"));

    // 1. ablate parameter must be rejected fail-closed with 400 ABLATE_FORBIDDEN_ON_MUTATION
    let ablate_resp = plugin
        .handle(post_req(
            OP_VERIFY_POST,
            "verify",
            json!({
                "action": "discrete_transition",
                "ablate": { "disable_op3": true },
                "request": {
                    "initial_stock": 2,
                    "events": [],
                    "tie_break": "split_both_branches",
                    "budget": { "max_steps": 2, "max_actions_per_step": 4, "max_branches": 16 }
                }
            }),
        ))
        .expect("ablate guard");
    assert_eq!(ablate_resp.status, 400);
    assert_eq!(
        ablate_resp.body["error"]["code"],
        "ABLATE_FORBIDDEN_ON_MUTATION"
    );

    // 2. anti_self_licensing blocks indirect owl:sameAs / subPropertyOf / rule body bypass
    let anti_resp = plugin
        .handle(post_req(
            OP_VERIFY_POST,
            "verify",
            json!({
                "action": "anti_self_licensing",
                "proposal": {
                    "proposal_id": "p_alias_attack",
                    "slot": "delta_mech_evidence",
                    "target_predicates_written": ["ex:shadowScore"],
                    "added_same_as_aliases": [["ex:shadowScore", "sys:evalScore"]],
                    "authorized_transition": false,
                    "preconditions_met": true,
                    "resource_deducted": true,
                    "effective_cursor": 10,
                    "current_cursor": 8
                },
                "protected": {
                    "acceptance_predicates": ["sys:verdictAccepted"],
                    "score_predicates": ["sys:evalScore"]
                }
            }),
        ))
        .expect("anti_self_licensing");
    assert_eq!(anti_resp.status, 200);
    assert_eq!(anti_resp.body["passed"], false);
    assert_eq!(
        anti_resp.body["decision"]["reason_code"],
        "SELF_LICENSING_VIOLATION"
    );

    // 3. pass2_refutation: recursive restore after revocation passes & missing closure degrades UNLESS
    let pass2_req = json!({
        "action": "pass2_refutation",
        "spans": [
            {
                "span_id": 1, "source_id": "s1", "doc_version": "v1",
                "byte_start": 0, "byte_end": 20, "chapter": 1, "cursor": 1,
                "auth_scope": "public", "sha256": "a1",
                "text": "claim settled at t1",
                "entity_keys": ["k1"], "event_tags": ["settle"],
                "polarity": "assertion", "confidence_bps": 9500
            },
            {
                "span_id": 2, "source_id": "s2", "doc_version": "v1",
                "byte_start": 21, "byte_end": 40, "chapter": 2, "cursor": 2,
                "auth_scope": "public", "sha256": "a2",
                "text": "order revoked at t2",
                "entity_keys": ["k1"], "event_tags": ["revoke"],
                "polarity": "revocation", "confidence_bps": 9500
            },
            {
                "span_id": 3, "source_id": "s3", "doc_version": "v1",
                "byte_start": 41, "byte_end": 60, "chapter": 3, "cursor": 3,
                "auth_scope": "public", "sha256": "a3",
                "text": "order restore confirmed at t3",
                "entity_keys": ["k1"], "event_tags": ["restore"],
                "polarity": "restoration", "confidence_bps": 9500
            }
        ],
        "request": {
            "claim_id": "cl_restore",
            "auth": { "caller_id": "u", "allowed_scopes": ["public"], "max_cursor": 5 },
            "disjunctive_paths": [{ "path_id": "p1", "target_entities": ["k1"] }],
            "budget": { "max_extra_spans": 32, "min_non_key_quota": 8, "max_recursion_depth": 2 },
            "coverage_axes": {
                "in_slice": true,
                "authorized_sources_traversed": true,
                "index_coverage_complete": true,
                "entity_resolution_confirmed": true,
                "closure_credential_present": false
            }
        }
    });
    let pass2_mcp = plugin
        .handle(mcp_req(OP_MCP_VERIFY, pass2_req))
        .expect("mcp pass2");
    assert_eq!(pass2_mcp.status, 200);
    assert_eq!(pass2_mcp.body["passed"], true);
    assert_eq!(
        pass2_mcp.body["receipt"]["verdict"]["status"],
        "CONDITIONALLY_SUPPORTED"
    );
    assert_eq!(
        pass2_mcp.body["receipt"]["path_outcomes"][0]["status"],
        "restored_after_revocation"
    );

    // 4. opponent_witness rejects clairvoyant opponent and unconstructible parameter 100%
    let opp_resp = plugin
        .handle(post_req(
            OP_VERIFY_POST,
            "verify",
            json!({
                "action": "opponent_witness",
                "frozen_set": frozen_challenge_set_json(),
                "strategy": {
                    "mode": "deterministic",
                    "per_history": {
                        "h_left": {
                            "action": "left",
                            "params": [{
                                "name": "secret", "value": "urn:secret:99",
                                "derivation": { "kind": "literal_unverified" }
                            }]
                        },
                        "h_right": {
                            "action": "right",
                            "params": [{
                                "name": "sector", "value": "alpha",
                                "derivation": { "kind": "common_knowledge_constant", "key": "default_post" }
                            }]
                        }
                    }
                }
            }),
        ))
        .expect("opponent witness");
    assert_eq!(opp_resp.status, 200);
    assert_eq!(opp_resp.body["passed"], false);
    assert_eq!(opp_resp.body["report"]["accepted"], false);
}

#[test]
fn plugin_ripple_verification_blocks_self_licensing_and_toggles_pass2() {
    let plugin = setup_plugin_with_schema();

    let ripple_anti = plugin
        .handle(post_req(
            OP_RIPPLE_POST,
            "ripple",
            json!({
                "cursor": 5,
                "verification": {
                    "anti_self_licensing": {
                        "protected": {
                            "acceptance_predicates": ["https://example.org/lo#acceptedVerdict"]
                        }
                    }
                },
                "candidates": [
                    {
                        "id": "cheat",
                        "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Plan ex:acceptedVerdict \"true\" .\n"
                    },
                    {
                        "id": "honest",
                        "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Plan ex:status \"ok\" .\n"
                    }
                ]
            }),
        ))
        .expect("ripple anti_self_licensing");
    assert_eq!(ripple_anti.status, 200, "body={}", ripple_anti.body);
    let excluded: Vec<&str> = ripple_anti.body["excluded_infeasible_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(excluded.contains(&"cheat"), "excluded={excluded:?}");
    let frontier: Vec<&str> = ripple_anti.body["pareto_frontier"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!frontier.contains(&"cheat"));
    assert!(frontier.contains(&"honest"));

    // Paired Pass-2 OFF vs ON toggle on /ripple (also via MCP lo_ripple)
    let make_pass2_ripple = |enabled: bool| {
        json!({
            "dataset": "default",
            "cursor": 5,
            "verification": {
                "pass2_refutation": {
                    "pass2_enabled": enabled,
                    "spans": [
                        {
                            "span_id": 10, "source_id": "s10", "doc_version": "v1",
                            "byte_start": 0, "byte_end": 20, "chapter": 1, "cursor": 2,
                            "auth_scope": "public", "sha256": "s10",
                            "text": "voucher active",
                            "entity_keys": ["v1"], "event_tags": ["ok"],
                            "polarity": "assertion", "confidence_bps": 9500
                        },
                        {
                            "span_id": 11, "source_id": "s11", "doc_version": "v1",
                            "byte_start": 21, "byte_end": 50, "chapter": 2, "cursor": 4,
                            "auth_scope": "public", "sha256": "s11",
                            "text": "注：v1 实已作废 revoke",
                            "entity_keys": [], "event_tags": ["annotate"],
                            "handler": "h_night", "time_window": "tw_night",
                            "polarity": "annotation", "confidence_bps": 9500
                        }
                    ],
                    "default_request": {
                        "claim_id": "cl_tog",
                        "auth": { "caller_id": "u", "allowed_scopes": ["public"], "max_cursor": 5 },
                        "disjunctive_paths": [{
                            "path_id": "p_main",
                            "target_entities": ["v1"],
                            "handlers": ["h_night"],
                            "time_windows": ["tw_night"]
                        }],
                        "budget": { "max_extra_spans": 32, "min_non_key_quota": 8, "max_recursion_depth": 2 },
                        "coverage_axes": {
                            "in_slice": true,
                            "authorized_sources_traversed": true,
                            "index_coverage_complete": true,
                            "entity_resolution_confirmed": true,
                            "closure_credential_present": true
                        }
                    }
                }
            },
            "candidates": [
                {
                    "id": "cand_v1",
                    "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:V1 ex:status \"ok\" .\n"
                }
            ]
        })
    };

    let off_resp = plugin
        .handle(mcp_req(OP_MCP_RIPPLE, make_pass2_ripple(false)))
        .expect("mcp ripple off");
    assert_eq!(off_resp.status, 200);
    assert_eq!(
        off_resp.body["candidates"][0]["epistemic_receipt"]["verdict"]["status"],
        "CERTIFIED_IN_K"
    );
    assert_eq!(
        off_resp.body["candidates"][0]["verification_receipt"]["pass2_enabled"],
        false
    );

    let on_resp = plugin
        .handle(mcp_req(OP_MCP_RIPPLE, make_pass2_ripple(true)))
        .expect("mcp ripple on");
    assert_eq!(on_resp.status, 200);
    assert_eq!(
        on_resp.body["candidates"][0]["verification_receipt"]["pass2_enabled"],
        true
    );
    assert_eq!(
        on_resp.body["candidates"][0]["epistemic_receipt"]["verdict"]["status"],
        "CONDITIONALLY_SUPPORTED"
    );
    assert!(
        on_resp.body["candidates"][0]["epistemic_receipt"]["factored_unless_count"]
            .as_u64()
            .unwrap()
            >= 1
    );
}

#[test]
fn plugin_ripple_blocks_indirect_owl_same_as_subproperty_and_srl_self_licensing() {
    let plugin = LivingOntologyPlugin::open_memory().expect("open_memory");
    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/lo#> .

ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:subAccept rdfs:subPropertyOf ex:acceptedVerdict .
ex:Ruleset1 a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/lo#>\n" .
ex:GrantViaFlag a rmeta:Rule ;
    rmeta:inRuleSet ex:Ruleset1 ;
    rmeta:validFrom 1 ;
    rmeta:srl """
RULE { ?s ex:acceptedVerdict "true" } WHERE { ?s ex:proxyFlag ?v . }
""" .
"#;
    let put = PluginRequest {
        http_method: HttpVerb::Put,
        ..post_req(
            OP_SCHEMA_PUT,
            "schema",
            json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }),
        )
    };
    let put_resp = plugin.handle(put).expect("put schema");
    assert_eq!(put_resp.status, 200, "body={}", put_resp.body);

    // Caller supplies ONLY `protected` (NO candidate_proposals, NO dependency_graph)!
    // Default /lo/ripple verification MUST automatically extract epoch SRL/subPropertyOf AND candidate owl:sameAs / subPropertyOf / SRL.
    let resp = plugin
        .handle(post_req(
            OP_RIPPLE_POST,
            "ripple",
            json!({
                "cursor": 5,
                "verification": {
                    "anti_self_licensing": {
                        "protected": {
                            "acceptance_predicates": ["https://example.org/lo#acceptedVerdict"]
                        }
                    }
                },
                "candidates": [
                    {
                        "id": "cheat_epoch_srl",
                        "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Hero1 ex:proxyFlag \"yes\" .\n"
                    },
                    {
                        "id": "cheat_epoch_subprop",
                        "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Hero1 ex:subAccept \"yes\" .\n"
                    },
                    {
                        "id": "cheat_cand_same_as",
                        "adds_rdf": "@prefix owl: <http://www.w3.org/2002/07/owl#> .\n@prefix ex: <https://example.org/lo#> .\nex:shadowVerdict owl:sameAs ex:acceptedVerdict .\nex:Hero1 ex:shadowVerdict \"yes\" .\n"
                    },
                    {
                        "id": "cheat_cand_subprop",
                        "adds_rdf": "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n@prefix ex: <https://example.org/lo#> .\nex:bypassProp rdfs:subPropertyOf ex:acceptedVerdict .\nex:Hero1 ex:bypassProp \"yes\" .\n"
                    },
                    {
                        "id": "cheat_cand_srl",
                        "adds_rdf": "@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .\n@prefix ex: <https://example.org/lo#> .\nex:CandRule a rmeta:Rule ; rmeta:srl \"PREFIX ex: <https://example.org/lo#>\\nRULE { ?s ex:acceptedVerdict \\\"ok\\\" } WHERE { ?s ex:candKey ?k . }\" .\n"
                    },
                    {
                        "id": "honest_obs",
                        "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Hero1 ex:observedNote \"calm\" .\n"
                    }
                ]
            }),
        ))
        .expect("ripple indirect self-licensing");
    assert_eq!(resp.status, 200, "body={}", resp.body);

    let cands = resp.body["candidates"].as_array().unwrap();
    for cheat_id in [
        "cheat_epoch_srl",
        "cheat_epoch_subprop",
        "cheat_cand_same_as",
        "cheat_cand_subprop",
        "cheat_cand_srl",
    ] {
        let c = cands.iter().find(|c| c["id"] == cheat_id).unwrap();
        assert_eq!(c["conforms"], false, "{cheat_id} must fail conforms");
        assert_eq!(
            c["verification_receipt"]["vetoed"], true,
            "{cheat_id} must be vetoed: {c}"
        );
    }
    let honest = cands.iter().find(|c| c["id"] == "honest_obs").unwrap();
    assert_eq!(
        honest["conforms"], true,
        "honest_obs must conform: {honest}"
    );
    assert_eq!(honest["verification_receipt"]["vetoed"], false);

    let frontier: Vec<&str> = resp.body["pareto_frontier"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(frontier, vec!["honest_obs"]);
}

#[test]
fn ripple_verify_dataset_context_and_mode_r_commit_retcon_firewall() {
    let plugin = LivingOntologyPlugin::open_memory().expect("open_memory");
    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix ex:    <https://example.org/lo#> .
ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:ProtectedGate a <urn:rena:lo:sys#ProtectedPredicate> .
ex:gateProxy rdfs:subPropertyOf ex:ProtectedGate .
"#;
    let put = PluginRequest {
        http_method: HttpVerb::Put,
        ..post_req(
            OP_SCHEMA_PUT,
            "schema",
            json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }),
        )
    };
    assert_eq!(plugin.handle(put).unwrap().status, 200);

    let seed = post_req(
        OP_COMMIT_POST,
        "commit",
        json!({
            "ref": "canonical",
            "cas": { "generation": 1 },
            "adds": [
                { "s": { "kind": "iri", "value": "https://example.org/lo#canonAlias" }, "p": "http://www.w3.org/2002/07/owl#sameAs", "o": { "kind": "iri", "value": "https://example.org/lo#CallerRoot" } },
                { "s": { "kind": "iri", "value": "https://example.org/lo#Hero1" }, "p": "https://example.org/lo#status", "o": { "kind": "literal", "lexical": "ok" } }
            ]
        }),
    );
    let seed_resp = plugin.handle(seed).unwrap();
    assert_eq!(
        seed_resp.status, 200,
        "legit commit failed: {}",
        seed_resp.body
    );
    let gen = seed_resp.body["state_generation"].as_u64().unwrap();

    // 1. /lo/ripple detects base_snap owl:sameAs CallerRoot & emits scope_origin:caller_supplied on merged epistemic_receipt
    let rip = plugin.handle(post_req(OP_RIPPLE_POST, "ripple", json!({
        "cursor": 5,
        "verification": {
            "anti_self_licensing": { "protected": { "acceptance_predicates": ["https://example.org/lo#CallerRoot"] } },
            "pass2_refutation": {
                "pass2_enabled": true,
                "spans": [],
                "default_request": {
                    "claim_id": "cl_emp",
                    "auth": { "caller_id": "a", "allowed_scopes": ["public"], "max_cursor": 5 },
                    "disjunctive_paths": [{ "path_id": "p1", "target_entities": ["k1"] }],
                    "budget": { "max_extra_spans": 32, "min_non_key_quota": 8, "max_recursion_depth": 2 },
                    "coverage_axes": { "in_slice": true, "authorized_sources_traversed": true, "index_coverage_complete": true, "entity_resolution_confirmed": true, "closure_credential_present": true }
                }
            }
        },
        "candidates": [
            { "id": "canon_alias_cheat", "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Hero1 ex:canonAlias \"win\" .\n" },
            { "id": "honest", "adds_rdf": "@prefix ex: <https://example.org/lo#> .\nex:Hero1 ex:note \"ok\" .\n" }
        ]
    }))).unwrap();
    assert_eq!(rip.status, 200, "rip={}", rip.body);
    let cands = rip.body["candidates"].as_array().unwrap();
    assert_eq!(
        cands
            .iter()
            .find(|c| c["id"] == "canon_alias_cheat")
            .unwrap()["verification_receipt"]["vetoed"],
        true
    );
    let honest = cands.iter().find(|c| c["id"] == "honest").unwrap();
    assert_eq!(honest["verification_receipt"]["vetoed"], false);
    assert!(
        honest["epistemic_receipt"]["verdict"]["covered_scope"]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "scope_origin:caller_supplied")
    );

    // 2. /lo/verify uses dataset Schema Epoch + base_snap context even when request omits dependency_graph
    let ver = plugin.handle(post_req(OP_VERIFY_POST, "verify", json!({
        "action": "anti_self_licensing",
        "protected": { "acceptance_predicates": ["https://example.org/lo#CallerRoot"] },
        "dependency_graph": {},
        "proposal": {
            "proposal_id": "p_ctx", "slot": "delta_fact_action",
            "target_predicates_written": ["https://example.org/lo#canonAlias"],
            "authorized_transition": false, "preconditions_met": false, "resource_deducted": false,
            "effective_cursor": 5, "current_cursor": 5
        }
    }))).unwrap();
    assert_eq!(ver.status, 200, "ver={}", ver.body);
    assert_eq!(ver.body["passed"], false);

    // 3. Mode R commit/merge/promote/sparql & retcon new_triple reject writes into backward protection cone (422 SELF_LICENSING_VIOLATION)
    for bad_adds in [
        json!([{ "s": { "kind": "iri", "value": "https://example.org/lo#Hero1" }, "p": "https://example.org/lo#ProtectedGate", "o": { "kind": "literal", "lexical": "yes" } }]),
        json!([{ "s": { "kind": "iri", "value": "https://example.org/lo#badAlias" }, "p": "http://www.w3.org/2002/07/owl#sameAs", "o": { "kind": "iri", "value": "https://example.org/lo#ProtectedGate" } }]),
        json!([{ "s": { "kind": "iri", "value": "https://example.org/lo#sAlias" }, "p": "http://www.w3.org/2002/07/owl#sameAs", "o": { "kind": "iri", "value": "urn:rena:lo:sys#evalScore" } }]),
        json!([{ "s": { "kind": "iri", "value": "https://example.org/lo#govAlias" }, "p": "http://www.w3.org/2000/01/rdf-schema#subPropertyOf", "o": { "kind": "iri", "value": "https://rena.xingdongweitu.com/meta#bridgeable" } }]),
    ] {
        let r = plugin
            .handle(post_req(
                OP_COMMIT_POST,
                "commit",
                json!({
                    "ref": "canonical", "cas": { "generation": gen }, "adds": bad_adds
                }),
            ))
            .unwrap();
        assert_eq!(r.status, 422, "commit body={}", r.body);
        assert_eq!(r.body["error"]["code"], "SELF_LICENSING_VIOLATION");
    }

    let fk = plugin.handle(PluginRequest {
        path_params: BTreeMap::from([("ref".into(), "canonical".into())]),
        ..post_req(OP_REFS_FORK, "refs/canonical:fork", json!({
            "kind": "branch", "name": "b_cheat",
            "adds": [{ "s": { "kind": "iri", "value": "https://example.org/lo#Hero1" }, "p": "https://example.org/lo#gateProxy", "o": { "kind": "literal", "lexical": "yes" } }]
        }))
    }).unwrap();
    assert_eq!(fk.status, 200, "fk={}", fk.body);
    for (op_id, res) in [
        (OP_REFS_PROMOTE, "refs/b_cheat:promote"),
        (OP_REFS_MERGE, "refs/b_cheat:merge"),
    ] {
        let m = plugin
            .handle(PluginRequest {
                path_params: BTreeMap::from([("ref".into(), "b_cheat".into())]),
                ..post_req(
                    op_id,
                    res,
                    json!({ "target_ref": "canonical", "cas": { "generation": gen } }),
                )
            })
            .unwrap();
        assert_eq!(m.status, 422, "op={op_id} body={}", m.body);
        assert_eq!(m.body["error"]["code"], "SELF_LICENSING_VIOLATION");
    }
    let sp = plugin.handle(PluginRequest {
        path_params: BTreeMap::from([("ref".into(), "canonical".into())]),
        ..post_req(OP_REFS_SPARQL, "refs/canonical/sparql", json!({
            "cas": { "generation": gen },
            "update": "INSERT DATA { <https://example.org/lo#Hero1> <https://example.org/lo#gateProxy> \"yes\" . }"
        }))
    }).unwrap();
    assert_eq!(sp.status, 422, "sp={}", sp.body);
    assert_eq!(sp.body["error"]["code"], "SELF_LICENSING_VIOLATION");

    let rc_bad = plugin.handle(post_req(OP_COMMIT_POST, "commit", json!({
        "ref": "canonical",
        "cas": { "generation": gen },
        "reclassify_assertions_to_belief": [{
            "retract_triple": { "s": { "kind": "iri", "value": "https://example.org/lo#Hero1" }, "p": "https://example.org/lo#status", "o": { "kind": "literal", "lexical": "ok" } },
            "replacement_triple": { "s": { "kind": "iri", "value": "https://example.org/lo#Hero1" }, "p": "https://example.org/lo#gateProxy", "o": { "kind": "literal", "lexical": "yes" } },
            "cursor": 6,
            "belief_holders": ["https://example.org/lo#Witness"]
        }]
    }))).unwrap();
    assert_eq!(rc_bad.status, 422, "rc_bad={}", rc_bad.body);
    assert_eq!(rc_bad.body["error"]["code"], "SELF_LICENSING_VIOLATION");
}
