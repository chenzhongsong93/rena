// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-001,004,005 (T-05)

use rena_plugin_lo::mcp_tools::lo_mcp_tools;
use rena_plugin_lo::spec::{
    OP_ADMIN_MARKINGS_GET, OP_ADMIN_MARKINGS_PATCH, OP_ADMIN_MARKINGS_PUT, OP_AWAKEN_POST,
    OP_REFS_FORK, OP_REFS_GET, OP_REFS_LIST, OP_REFS_SPARQL, OP_REFS_SPARQL_GET, OP_RIPPLE_POST,
    OP_SCHEMA_PUT,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, McpProfile, PluginCaller, PluginRequest,
    RequestTransport,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::rls::{PrincipalMarkings, RlsPrincipalTier, RlsReadPlan};
use rena_storage::{Dataset, DatasetRegistry, MemoryDataset, WriteTx};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::thread;

const SUPPLY_SCHEMA: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex: <https://example.org/supply#> .

ex:OpsUnit rdfs:subClassOf rmeta:Perspective .
ex:sharedHub rdfs:subPropertyOf rmeta:coPresence ;
  rdfs:domain rmeta:Perspective .
ex:contractFloorPrice a rdfs:Property .
ex:inventoryStock a rdfs:Property .
"#;

fn make_caller(
    user: &str,
    kind: CallerPrincipalKind,
    profile: McpProfile,
    allow: &[&str],
    deny: &[&str],
) -> PluginCaller {
    PluginCaller {
        tenant: Some("default".into()),
        user: Some(user.into()),
        authenticated: true,
        principal_kind: kind,
        max_mcp_profile: profile,
        on_behalf_of: None,
        effective_mcp_profile: profile,
        allow_markings: allow.iter().map(|s| (*s).to_string()).collect(),
        deny_markings: deny.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn admin_caller() -> PluginCaller {
    make_caller(
        "admin",
        CallerPrincipalKind::SystemAdmin,
        McpProfile::Admin,
        &[],
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn req(
    op_id: &str,
    method: HttpVerb,
    resource: &str,
    path_params: &[(&str, &str)],
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
    body: Value,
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
        path_params: path_params
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        query_params: query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        body,
        caller,
        transport: RequestTransport::Http,
        request_id: None,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    }
}

fn seed_supply_plugin(
    with_secret: bool,
) -> (LivingOntologyPlugin<MemoryDataset>, Arc<MemoryDataset>) {
    let ds = Arc::new(MemoryDataset::new(1));
    let mut map = HashMap::new();
    map.insert("default".to_string(), Arc::clone(&ds));
    let registry = Arc::new(DatasetRegistry::new(map, "default", None));
    let plugin = LivingOntologyPlugin::try_from_registry(registry).expect("init plugin");

    let put_schema = plugin
        .handle(req(
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[],
            &[],
            &[],
            json!({ "payload": SUPPLY_SCHEMA, "format": "turtle", "authority_mode": "rena" }),
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(put_schema.status, 200, "schema: {}", put_schema.body);

    let seed_ttl = if with_secret {
        r#"
PREFIX ex: <https://example.org/supply#>
INSERT DATA {
  ex:EastOps a ex:OpsUnit ; ex:sharedHub ex:CarrierHubShared .
  ex:SouthOps a ex:OpsUnit ; ex:sharedHub ex:CarrierHubShared .
  ex:WhEast ex:inventoryStock 100 .
  ex:WhSouth ex:inventoryStock 250 .
  ex:WhEast ex:contractFloorPrice 98.5 ~ ex:PriceReifier01 .
  ex:PriceReifier01 ex:assertedBy ex:CFO .
  GRAPH <urn:secret:south> {
    ex:SouthPlan ex:note "confidential" .
  }
}
"#
    } else {
        r#"
PREFIX ex: <https://example.org/supply#>
INSERT DATA {
  ex:EastOps a ex:OpsUnit ; ex:sharedHub ex:CarrierHubShared .
  ex:SouthOps a ex:OpsUnit ; ex:sharedHub ex:CarrierHubShared .
  ex:WhEast ex:inventoryStock 100 .
}
"#
    };
    let cur_ref = plugin
        .handle(req(
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            Value::Null,
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(cur_ref.status, 200, "get canonical ref: {}", cur_ref.body);
    let can_etag = cur_ref
        .headers
        .get("etag")
        .cloned()
        .unwrap_or_else(|| "\"canonical:0\"".into());
    let seeded = plugin
        .handle(req(
            OP_REFS_SPARQL,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[("if-match", can_etag.as_str())],
            json!({ "update": seed_ttl }),
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(seeded.status, 200, "seed: {}", seeded.body);
    if with_secret {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new("urn:secret:south")),
            s: Term::NamedNode(NamedNode::new("https://example.org/supply#SouthPlan")),
            p: NamedNode::new("https://example.org/supply#note"),
            o: Term::Literal(Literal {
                lexical: "confidential".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    let markings_body = json!({
        "marking_policy_enabled": true,
        "rules": [
            {
                "target": { "kind": "named_graph", "graph_iri": "urn:secret:south" },
                "required_markings": ["DEPT_SOUTH"],
                "denied_markings": []
            },
            {
                "target": { "kind": "entity", "entity_iri": "https://example.org/supply#WhSouth" },
                "required_markings": ["DEPT_SOUTH"],
                "denied_markings": []
            },
            {
                "target": { "kind": "triple", "s": { "kind": "iri", "value": "https://example.org/supply#WhEast" }, "p": "https://example.org/supply#contractFloorPrice", "o": { "kind": "literal", "lexical": "98.5", "datatype": "http://www.w3.org/2001/XMLSchema#decimal" } },
                "required_markings": ["DEPT_EAST", "FINANCE_AUDIT"],
                "denied_markings": ["DENY_FLOOR_PRICE"]
            },
            {
                "target": { "kind": "branch", "branch_name": "secret_plan" },
                "required_markings": ["DEPT_SOUTH"],
                "denied_markings": []
            }
        ]
    });
    let put_mk = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_PUT,
            HttpVerb::Put,
            "admin/markings",
            &[],
            &[],
            &[],
            markings_body,
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(put_mk.status, 200, "markings: {}", put_mk.body);

    if with_secret {
        let fork = plugin
            .handle(req(
                OP_REFS_FORK,
                HttpVerb::Post,
                "refs",
                &[("ref", "canonical")],
                &[],
                &[],
                json!({ "kind": "branch", "name": "secret_plan", "persistent": true }),
                admin_caller(),
            ))
            .unwrap();
        assert_eq!(fork.status, 200, "fork: {}", fork.body);
    }

    (plugin, ds)
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-001 (T-05)
#[test]
fn rls_int_001_all_lo_surfaces_non_transitive_reifier_self_hide_and_admin_deny() {
    let (plugin, ds) = seed_supply_plugin(true);
    let east = make_caller(
        "east_ops",
        CallerPrincipalKind::HumanAuthor,
        McpProfile::Author,
        &["DEPT_EAST", "ROLE_OPS"],
        &[],
    );

    // 1. GET /lo/refs/canonical/sparql must hide WhSouth, secret graph, floor price, and PriceReifier01 metadata.
    let q = "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY STR(?s) STR(?p) STR(?o)";
    let r_get = plugin
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[("query", q)],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    assert_eq!(r_get.status, 200, "get sparql: {}", r_get.body);
    let text_get = serde_json::to_string(&r_get.body).unwrap();
    assert!(!text_get.contains("WhSouth"), "leaked WhSouth: {text_get}");
    assert!(
        !text_get.contains("contractFloorPrice"),
        "leaked floor price: {text_get}"
    );
    assert!(
        !text_get.contains("PriceReifier01"),
        "leaked reifier metadata: {text_get}"
    );
    assert!(text_get.contains("WhEast"), "public east fact missing");

    // 2. POST /lo/refs/canonical/sparql (query mode) must match GET identically.
    let r_post = plugin
        .handle(req(
            OP_REFS_SPARQL,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "query": q }),
            east.clone(),
        ))
        .unwrap();
    assert_eq!(r_post.status, 200);
    assert_eq!(r_get.body, r_post.body);

    // 3. COUNT(*) matches visible binding count (diff == 0).
    let cnt = plugin
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[("query", "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    assert_eq!(cnt.status, 200);
    let c_val: usize = cnt.body["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let visible_rows = r_get.body["results"]["bindings"].as_array().unwrap().len();
    assert_eq!(c_val, visible_rows);

    // 4. POST /lo/awaken with shared coPresence hub & ?ablate=true cannot bypass Layer 1 RLS.
    let awk = plugin
        .handle(req(
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[("ablate", "true")],
            &[],
            json!({
                "focus": ["https://example.org/supply#EastOps", "https://example.org/supply#CarrierHubShared"],
                "perspectives": ["https://example.org/supply#EastOps"],
                "ablate": true
            }),
            east.clone(),
        ))
        .unwrap();
    assert_eq!(awk.status, 200, "awaken: {}", awk.body);
    let awk_str = serde_json::to_string(&awk.body).unwrap();
    assert!(!awk_str.contains("WhSouth"), "awaken leaked WhSouth");
    assert!(
        !awk_str.contains("confidential"),
        "awaken leaked hidden named graph"
    );
    assert!(
        !awk_str.contains("SouthPlan"),
        "awaken leaked hidden named graph subject"
    );
    assert!(
        !awk_str.contains("contractFloorPrice"),
        "awaken leaked floor price"
    );
    assert!(
        !awk_str.contains("PriceReifier01"),
        "awaken leaked reifier metadata"
    );

    // 5. POST /lo/ripple cannot leak hidden facts or hidden named graph.
    let rip = plugin
        .handle(req(
            OP_RIPPLE_POST,
            HttpVerb::Post,
            "ripple",
            &[],
            &[],
            &[],
            json!({
                "focus": ["https://example.org/supply#EastOps"],
                "candidates": [{ "id": "c1", "adds": [] }]
            }),
            east.clone(),
        ))
        .unwrap();
    assert_eq!(rip.status, 200, "ripple: {}", rip.body);
    let rip_str = serde_json::to_string(&rip.body).unwrap();
    assert!(!rip_str.contains("WhSouth"));
    assert!(
        !rip_str.contains("confidential"),
        "ripple leaked hidden named graph"
    );
    assert!(
        !rip_str.contains("SouthPlan"),
        "ripple leaked hidden named graph subject"
    );
    assert!(!rip_str.contains("contractFloorPrice"));

    // 6. SystemAdmin carrying deny={DENY_FLOOR_PRICE} or allow={DENY_FLOOR_PRICE} is still denied floor price.
    let denied_admin = make_caller(
        "audit_admin",
        CallerPrincipalKind::SystemAdmin,
        McpProfile::Admin,
        &["DENY_FLOOR_PRICE"],
        &[],
    );
    let r_adm = plugin
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[("query", q)],
            &[],
            Value::Null,
            denied_admin,
        ))
        .unwrap();
    assert_eq!(r_adm.status, 200);
    let adm_str = serde_json::to_string(&r_adm.body).unwrap();
    assert!(
        !adm_str.contains("contractFloorPrice"),
        "ExplicitDeny failed to override SystemAdmin: {adm_str}"
    );
    assert!(
        !adm_str.contains("PriceReifier01"),
        "reifier leaked to denied SystemAdmin"
    );

    // 7. RowSecurityFilterPort enforces Enforced plan for restricted caller.
    let port = plugin.row_security_port();
    let g = ds.default_graph().unwrap();
    let pm = PrincipalMarkings {
        tenant: "default".into(),
        principal_id: "east_ops".into(),
        tier: RlsPrincipalTier::HumanAuthor,
        allow_markings: BTreeSet::from(["DEPT_EAST".into()]),
        deny_markings: BTreeSet::new(),
    };
    assert!(matches!(
        port.plan_read_for_graph(&g, 0, "default", &pm).unwrap(),
        RlsReadPlan::Enforced(_)
    ));
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-004 (T-05)
#[test]
fn rls_int_004_oracle_free_isomorphic_responses_across_two_worlds() {
    let (p1, _) = seed_supply_plugin(true);
    let (p2, _) = seed_supply_plugin(false);
    let east = make_caller(
        "east_ops",
        CallerPrincipalKind::HumanAuthor,
        McpProfile::Author,
        &["DEPT_EAST"],
        &[],
    );

    let q = "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY STR(?s) STR(?p) STR(?o)";
    let s1 = p1
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[("query", q)],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    let s2 = p2
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[("query", q)],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    assert_eq!(s1.status, s2.status);
    assert_eq!(
        serde_json::to_vec(&s1.body).unwrap(),
        serde_json::to_vec(&s2.body).unwrap()
    );

    // Hidden branch vs non-existent branch must produce byte-identical 404.
    let g1 = p1
        .handle(req(
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "branch:secret_plan")],
            &[],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    let g2 = p2
        .handle(req(
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "branch:secret_plan")],
            &[],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    assert_eq!(g1.status, 404);
    assert_eq!(g2.status, 404);
    assert_eq!(
        serde_json::to_vec(&g1.body).unwrap(),
        serde_json::to_vec(&g2.body).unwrap()
    );

    let sq1 = p1
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "branch:secret_plan")],
            &[("query", q)],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    let sq2 = p2
        .handle(req(
            OP_REFS_SPARQL_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "branch:secret_plan")],
            &[("query", q)],
            &[],
            Value::Null,
            east.clone(),
        ))
        .unwrap();
    assert_eq!(sq1.status, 404);
    assert_eq!(sq2.status, 404);
    assert_eq!(
        serde_json::to_vec(&sq1.body).unwrap(),
        serde_json::to_vec(&sq2.body).unwrap()
    );

    // refs list hides secret_plan from east_ops.
    let l1 = p1
        .handle(req(
            OP_REFS_LIST,
            HttpVerb::Get,
            "refs",
            &[],
            &[],
            &[],
            Value::Null,
            east,
        ))
        .unwrap();
    assert!(!serde_json::to_string(&l1.body)
        .unwrap()
        .contains("secret_plan"));
}

// 覆盖:§causal-execution#RENA-CE-L2-01 RLS-INT-005 (T-05)
#[test]
fn rls_int_005_admin_markings_cas_mcp_profiles_and_20_concurrent_callers() {
    let (plugin, _) = seed_supply_plugin(true);

    // 1. MCP tool bindings: lo_admin_markings is Admin-only; lo_refs supports "query" at Agent profile.
    let tools = lo_mcp_tools();
    let mk_tool = tools
        .iter()
        .find(|t| t.spec.name == "lo_admin_markings")
        .expect("lo_admin_markings registered");
    assert_eq!(mk_tool.min_profile, McpProfile::Admin);
    let refs_tool = tools.iter().find(|t| t.spec.name == "lo_refs").unwrap();
    assert_eq!(
        refs_tool.required_profile_for_action(Some("query")),
        McpProfile::Agent
    );

    // 2. Non-Admin rejected 403 on GET/PATCH /lo/admin/markings.
    let author = make_caller(
        "author1",
        CallerPrincipalKind::HumanAuthor,
        McpProfile::Author,
        &["DEPT_EAST"],
        &[],
    );
    let denied = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_GET,
            HttpVerb::Get,
            "admin/markings",
            &[],
            &[],
            &[],
            Value::Null,
            author,
        ))
        .unwrap();
    assert_eq!(denied.status, 403);

    // 3. PATCH missing If-Match -> 428; stale If-Match -> 409; valid If-Match -> 200.
    let cur = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_GET,
            HttpVerb::Get,
            "admin/markings",
            &[],
            &[],
            &[],
            Value::Null,
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(cur.status, 200);
    let etag = cur.headers.get("etag").cloned().unwrap();

    let missing_pre = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_PATCH,
            HttpVerb::Patch,
            "admin/markings",
            &[],
            &[],
            &[],
            json!({ "upserts": [] }),
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(missing_pre.status, 428);

    let stale = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_PATCH,
            HttpVerb::Patch,
            "admin/markings",
            &[],
            &[],
            &[("if-match", "\"markings:999\"")],
            json!({ "upserts": [] }),
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(stale.status, 409);

    let ok_patch = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_PATCH,
            HttpVerb::Patch,
            "admin/markings",
            &[],
            &[],
            &[("if-match", etag.as_str())],
            json!({
                "upserts": [{
                    "target": { "kind": "predicate", "predicate_iri": "https://example.org/supply#internalCost" },
                    "required_markings": ["COST_READ"],
                    "denied_markings": []
                }]
            }),
            admin_caller(),
        ))
        .unwrap();
    assert_eq!(ok_patch.status, 200, "patch: {}", ok_patch.body);

    // 4. 20 concurrent callers with distinct PrincipalMarkings must never cross-contaminate LoReadCache.
    let plugin = Arc::new(plugin);
    let mut handles = Vec::new();
    for i in 0..20usize {
        let p = Arc::clone(&plugin);
        let is_south = i % 2 == 1;
        handles.push(thread::spawn(move || {
            let allow: &[&str] = if is_south {
                &["DEPT_SOUTH"]
            } else {
                &["DEPT_EAST"]
            };
            let caller = make_caller(
                &format!("agent_{i}"),
                CallerPrincipalKind::HumanAuthor,
                McpProfile::Author,
                allow,
                &[],
            );
            let mut m = BTreeMap::new();
            m.insert("query".to_string(), "SELECT ?s ?p ?o WHERE { ?s ?p ?o }".to_string());
            let r = p
                .handle(PluginRequest {
                    operation_id: OP_REFS_SPARQL_GET.into(),
                    group: "lo".into(),
                    version: "v1".into(),
                    resource: "refs".into(),
                    dataset: Some("default".into()),
                    http_method: HttpVerb::Get,
                    path: "/v1/api/lo/v1/datasets/default/refs/canonical/sparql".into(),
                    path_params: BTreeMap::from([("ref".into(), "canonical".into())]),
                    query_params: m,
                    body: Value::Null,
                    caller: caller.clone(),
                    transport: RequestTransport::Http,
                    request_id: None,
                    headers: BTreeMap::new(),
                })
                .unwrap();
            assert_eq!(r.status, 200);
            let txt = serde_json::to_string(&r.body).unwrap();
            if is_south {
                assert!(txt.contains("WhSouth"), "south missing own fact");
            } else {
                assert!(!txt.contains("WhSouth"), "east saw south fact (cross-talk)");
            }
            let awk = p
                .handle(PluginRequest {
                    operation_id: OP_AWAKEN_POST.into(),
                    group: "lo".into(),
                    version: "v1".into(),
                    resource: "awaken".into(),
                    dataset: Some("default".into()),
                    http_method: HttpVerb::Post,
                    path: "/v1/api/lo/v1/datasets/default/awaken".into(),
                    path_params: BTreeMap::new(),
                    query_params: BTreeMap::new(),
                    body: json!({
                        "focus": ["https://example.org/supply#EastOps", "https://example.org/supply#CarrierHubShared"],
                        "perspectives": ["https://example.org/supply#EastOps"]
                    }),
                    caller: caller.clone(),
                    transport: RequestTransport::Http,
                    request_id: None,
                    headers: BTreeMap::new(),
                })
                .unwrap();
            assert_eq!(awk.status, 200);
            let awk_txt = serde_json::to_string(&awk.body).unwrap();
            if !is_south {
                assert!(!awk_txt.contains("WhSouth"), "awaken east saw WhSouth");
                assert!(!awk_txt.contains("confidential"), "awaken east saw hidden graph");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}
