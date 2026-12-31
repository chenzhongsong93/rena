use rena_plugin_lo::spec::{OP_AWAKEN_POST, OP_COMMIT_POST, OP_REFS_RECONCILE, OP_SCHEMA_PUT};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, PluginCaller, PluginRequest,
    RequestTransport,
};
use rena_storage::{DatasetRegistry, MemoryDataset};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

fn admin_caller() -> PluginCaller {
    PluginCaller {
        tenant: Some("default".into()),
        user: Some("admin".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::SystemAdmin,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn req(
    dataset: &str,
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
        dataset: Some(dataset.into()),
        http_method: method,
        path: format!("/v1/api/lo/v1/datasets/{dataset}/{resource}"),
        path_params: BTreeMap::new(),
        query_params: query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        body,
        caller: admin_caller(),
        transport: RequestTransport::Http,
        request_id: None,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_string()))
            .collect(),
    }
}

const SCHEMA: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix ex:    <https://example.org/p4#> .

ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:coPresence rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain ex:Agent .
ex:loc a owl:FunctionalProperty ; rmeta:perspectival true .
ex:LocShape a sh:NodeShape ;
    rmeta:validFrom 5 ;
    rmeta:perspectival true ;
    sh:targetClass ex:Unit ;
    sh:property [ sh:path ex:loc ; sh:maxCount 1 ] .
"#;

#[test]
fn plugin_reclassify_ablate_guard_and_mcp_14_tools() {
    let mut datasets = HashMap::new();
    datasets.insert("mode_r".into(), Arc::new(MemoryDataset::new(1)));
    datasets.insert("mode_u".into(), Arc::new(MemoryDataset::new(1)));
    let registry = Arc::new(DatasetRegistry::new(datasets, "mode_r", None));
    let plugin = LivingOntologyPlugin::try_from_registry(registry).unwrap();
    assert_eq!(plugin.mcp_tools().len(), 14);
    assert!(!plugin
        .mcp_tools()
        .iter()
        .any(|t| t.spec.name == "lo_retcon"));

    for (ds, mode) in [("mode_r", "rena"), ("mode_u", "upstream")] {
        let r = plugin
            .handle(req(
                ds,
                OP_SCHEMA_PUT,
                HttpVerb::Put,
                "schema",
                &[],
                &[],
                json!({ "payload": SCHEMA, "format": "turtle", "authority_mode": mode }),
            ))
            .unwrap();
        assert_eq!(r.status, 200);
    }

    for (op, m, res, body) in [
        (
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            json!({ "ablate": true, "adds": [] }),
        ),
        (
            OP_REFS_RECONCILE,
            HttpVerb::Post,
            "refs/canonical:reconcile",
            json!({ "cursor_watermark": 1, "ablate": true }),
        ),
    ] {
        let resp = plugin
            .handle(req("mode_r", op, m, res, &[], &[], body))
            .unwrap();
        assert_eq!(resp.status, 400, "op={op}");
        assert_eq!(resp.body["error"]["code"], "ABLATE_FORBIDDEN_ON_MUTATION");
    }

    let init_r = plugin
        .handle(req(
            "mode_r",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[("if-match", "1")],
            json!({
                "ref": "canonical",
                "sparql_update": "PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n\
                                  PREFIX ex: <https://example.org/p4#>\n\
                                  INSERT DATA {\n\
                                    ex:Auditor a ex:Agent .\n\
                                    ex:Unit1 a ex:Unit ; ex:coPresence ex:Auditor ; ex:loc ex:DepotA , ex:Pier .\n\
                                    [ <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( ex:Unit1 ex:loc ex:Pier )>> ; rmeta:cursor 5 ] .\n\
                                    ex:SlotL a rmeta:Open ; rmeta:about ex:Unit1 ; rmeta:onProperty ex:loc ; rmeta:candidate ex:DepotA , ex:HubB ; rmeta:keepOpen 1 .\n\
                                  }"
            }),
        ))
        .unwrap();
    assert_eq!(init_r.status, 200, "body={}", init_r.body);
    let can_gen = init_r.body["state_generation"].as_u64().unwrap();

    let awk = plugin
        .handle(req(
            "mode_r",
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            json!({ "cursor": 6, "focus": ["https://example.org/p4#Unit1"] }),
        ))
        .unwrap();
    assert_eq!(awk.status, 200);
    assert_eq!(awk.body["open_slots"].as_array().unwrap().len(), 1);
    assert_eq!(awk.body["shacl_violations"].as_array().unwrap().len(), 1);
    assert_eq!(awk.body["reclassify_hints"].as_array().unwrap().len(), 1);

    // Mode U canonical reclassify -> 409 AUTHORITY_CONFLICT
    let u_err = plugin
        .handle(req(
            "mode_u",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[],
            json!({
                "ref": "canonical",
                "reclassify_assertions_to_belief": [{
                    "retract_triple": { "s": { "kind": "iri", "value": "https://example.org/p4#Unit1" }, "p": "https://example.org/p4#loc", "o": { "kind": "iri", "value": "https://example.org/p4#DepotA" } },
                    "cursor": 6,
                    "belief_holders": ["https://example.org/p4#Auditor"]
                }]
            }),
        ))
        .unwrap();
    assert_eq!(u_err.status, 409);
    assert_eq!(u_err.body["error"]["code"], "AUTHORITY_CONFLICT");

    // Mode R POST /lo/commit reclassify_assertions_to_belief succeeds atomically
    let r_ok = plugin
        .handle(req(
            "mode_r",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[("if-match", &can_gen.to_string())],
            json!({
                "ref": "canonical",
                "reclassify_assertions_to_belief": [{
                    "retract_triple": { "s": { "kind": "iri", "value": "https://example.org/p4#Unit1" }, "p": "https://example.org/p4#loc", "o": { "kind": "iri", "value": "https://example.org/p4#DepotA" } },
                    "replacement_triple": { "s": { "kind": "iri", "value": "https://example.org/p4#Unit1" }, "p": "https://example.org/p4#loc", "o": { "kind": "iri", "value": "https://example.org/p4#HubB" } },
                    "cursor": 6,
                    "belief_holders": ["https://example.org/p4#Auditor"],
                    "valid_from_cursor": 2
                }]
            }),
        ))
        .unwrap();
    assert_eq!(r_ok.status, 200, "body={}", r_ok.body);
    assert_eq!(r_ok.body["committed"], true);
    assert_eq!(r_ok.body["retracted_count"], 1);
    assert_eq!(r_ok.body["belief_records_added"], 1);
}
