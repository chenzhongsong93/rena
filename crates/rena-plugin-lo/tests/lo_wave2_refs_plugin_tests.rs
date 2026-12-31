use rena_lo_spi::{
    now_epoch_ms, LO_OPEN_FACTS_GRAPH, LO_OPEN_SLOTS_GRAPH, LO_SYS_FACT_CURSOR, LO_SYS_SLOT_CURSOR,
    RMETA_CURSOR,
};
use rena_plugin_lo::spec::{
    OP_ADMIN_GC_POST, OP_ADMIN_QUOTA_GET, OP_ADMIN_QUOTA_PUT, OP_AWAKEN_POST, OP_COMMIT_POST,
    OP_FEED_GET, OP_MCP_AWAKEN, OP_MCP_COMMIT, OP_MCP_FEED, OP_MCP_RECONCILE, OP_MCP_REFS,
    OP_MCP_RIPPLE, OP_MCP_SCHEMA, OP_REFS_DELETE, OP_REFS_FORK, OP_REFS_GET, OP_REFS_LIST,
    OP_REFS_MERGE, OP_REFS_PROMOTE, OP_REFS_RECONCILE, OP_REFS_REVERT, OP_REFS_SPARQL,
    OP_RIPPLE_POST, OP_SCHEMA_PATCH, OP_SCHEMA_PUT,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, PluginCaller, PluginRequest,
    RequestTransport,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DatasetRegistry, MemoryDataset, WriteTx};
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
fn req_with(
    ds: &str,
    op_id: &str,
    method: HttpVerb,
    resource: &str,
    path_params: &[(&str, &str)],
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
    body: Value,
) -> PluginRequest {
    PluginRequest {
        operation_id: op_id.into(),
        group: "lo".into(),
        version: "v1".into(),
        resource: resource.into(),
        dataset: Some(ds.into()),
        http_method: method,
        path: format!("/v1/api/lo/v1/datasets/{ds}/{resource}"),
        path_params: path_params
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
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
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    }
}

fn mcp_req(ds: &str, op_id: &str, body: Value) -> PluginRequest {
    PluginRequest {
        operation_id: op_id.into(),
        group: "lo".into(),
        version: "v1".into(),
        resource: "mcp".into(),
        dataset: Some(ds.into()),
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

#[test]
fn mode_u_multi_graph_ripple_ttl_gc_quota_reconcile_and_mcp_tools() {
    let mut datasets = HashMap::new();
    let ds_u = Arc::new(MemoryDataset::new(1));
    let ds_r = Arc::new(MemoryDataset::new(1));
    datasets.insert("mode_u".to_string(), Arc::clone(&ds_u));
    datasets.insert("mode_r".to_string(), Arc::clone(&ds_r));
    let registry = Arc::new(DatasetRegistry::new(datasets, "mode_u", None));
    let plugin = LivingOntologyPlugin::try_from_registry(registry).expect("plugin boots");
    assert_eq!(plugin.resources().len(), 14);
    assert_eq!(plugin.mcp_tools().len(), 14);

    // 1. Mode U 一次锁定不可变 + 多命名图正典 + PATCH 428
    let put_u = plugin
        .handle(req_with(
            "mode_u",
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[],
            &[("expected_epoch", "0")],
            &[],
            json!({
                "payload": WIND_SCHEMA,
                "format": "turtle",
                "authority_mode": "upstream",
                "canonical_graphs": ["urn:g:facts", "urn:g:links"]
            }),
        ))
        .unwrap();
    assert_eq!(put_u.status, 200, "{:?}", put_u.body);
    assert_eq!(put_u.body["authority_mode"], "upstream");
    assert!(put_u.headers.contains_key("etag"));

    let flip_mode = plugin
        .handle(req_with(
            "mode_u",
            OP_SCHEMA_PATCH,
            HttpVerb::Patch,
            "schema",
            &[],
            &[],
            &[("if-match", "\"epoch:1\"")],
            json!({
                "payload": WIND_SCHEMA,
                "format": "turtle",
                "authority_mode": "rena"
            }),
        ))
        .unwrap();
    assert_eq!(
        flip_mode.status, 409,
        "immutable authority_mode must fail 409"
    );

    let missing_pre = plugin
        .handle(req_with(
            "mode_u",
            OP_SCHEMA_PATCH,
            HttpVerb::Patch,
            "schema",
            &[],
            &[],
            &[],
            json!({ "payload": WIND_SCHEMA, "format": "turtle" }),
        ))
        .unwrap();
    assert_eq!(missing_pre.status, 428);
    assert_eq!(missing_pre.body["error"]["code"], "PRECONDITION_REQUIRED");

    // Mode U 拒绝直写正典、持久化分支、正典 :promote
    let u_commit = plugin
        .handle(req_with(
            "mode_u",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[],
            &[],
            json!({ "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert")] }),
        ))
        .unwrap();
    assert_eq!(u_commit.status, 409);
    assert_eq!(u_commit.body["error"]["code"], "AUTHORITY_CONFLICT");

    let persistent_u_branch = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "branch", "persistent": true, "name": "illegal_perm" }),
        ))
        .unwrap();
    assert_eq!(persistent_u_branch.status, 409);

    // 2. 向正典命名图直写并验证 /feed 捕获与 /awaken 可见
    {
        let mut tx = ds_u.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new("urn:g:facts")),
            s: Term::NamedNode(NamedNode::new("https://example.org/lo#N1")),
            p: NamedNode::new("https://example.org/lo#status"),
            o: Term::Literal(Literal {
                lexical: "stable".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new(LO_OPEN_SLOTS_GRAPH)),
            s: Term::NamedNode(NamedNode::new("https://example.org/lo#SlotLate")),
            p: NamedNode::new(RMETA_CURSOR),
            o: Term::Literal(Literal {
                lexical: "9".into(),
                datatype: Some(NamedNode::new(
                    "http://www.w3.org/2001/XMLSchema#nonNegativeInteger",
                )),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new(LO_OPEN_SLOTS_GRAPH)),
            s: Term::NamedNode(NamedNode::new("https://example.org/lo#SlotLate")),
            p: NamedNode::new(LO_SYS_SLOT_CURSOR),
            o: Term::Literal(Literal {
                lexical: "9".into(),
                datatype: Some(NamedNode::new(
                    "http://www.w3.org/2001/XMLSchema#nonNegativeInteger",
                )),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new(LO_OPEN_FACTS_GRAPH)),
            s: Term::NamedNode(NamedNode::new("https://example.org/lo#FactLate")),
            p: NamedNode::new(LO_SYS_FACT_CURSOR),
            o: Term::Literal(Literal {
                lexical: "9".into(),
                datatype: Some(NamedNode::new(
                    "http://www.w3.org/2001/XMLSchema#nonNegativeInteger",
                )),
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    let feed1 = plugin
        .handle(req_with(
            "mode_u",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("since", "0")],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(feed1.status, 200);
    let gen1 = feed1.body["latest_generation"].as_u64().unwrap();
    assert!(gen1 > 0);
    assert!(!feed1.body["events"].as_array().unwrap().is_empty());

    // 3. OP6 /ripple: 多候选簇合并、Pareto、零 recommended、零污染
    let base_awaken = plugin
        .handle(req_with(
            "mode_u",
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            &[],
            json!({ "focus": ["https://example.org/lo#N1"], "cursor": 1 }),
        ))
        .unwrap();
    assert_eq!(base_awaken.status, 200);
    assert!(!base_awaken.body["signal_facets"]
        .as_array()
        .unwrap()
        .is_empty());

    let ripple_resp = plugin
        .handle(req_with(
            "mode_u",
            OP_RIPPLE_POST,
            HttpVerb::Post,
            "ripple",
            &[],
            &[],
            &[],
            json!({
                "focus": ["https://example.org/lo#N1"],
                "cursor": 1,
                "candidates": [
                    { "id": "c1", "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert")] },
                    { "id": "c2", "adds": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "alert"), json_quad("https://example.org/lo#N1", "https://example.org/lo#tag", "v1")] },
                    { "id": "c3", "deletes": [json_quad("https://example.org/lo#N1", "https://example.org/lo#status", "stable")] }
                ]
            }),
        ))
        .unwrap();
    assert_eq!(ripple_resp.status, 200, "{:?}", ripple_resp.body);
    assert!(ripple_resp.body.get("recommended").is_none());
    assert!(!ripple_resp.body["pareto_frontier"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(ripple_resp.body["clusters"].as_array().unwrap().len(), 2);

    let after_awaken = plugin
        .handle(req_with(
            "mode_u",
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            &[],
            json!({ "focus": ["https://example.org/lo#N1"], "cursor": 1 }),
        ))
        .unwrap();
    assert_eq!(after_awaken.status, 200);
    assert_eq!(
        after_awaken.body["signal_facets"],
        base_awaken.body["signal_facets"]
    );
    assert_eq!(after_awaken.body["meta"]["cache_hit"], true);

    // 4. 分枝 SPARQL Update + :fork + :revert + DELETE + TTL GC (409 ref_expired) + Quota (429)
    let br = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "branch", "name": "wt1", "ttl_ms": 60000 }),
        ))
        .unwrap();
    assert_eq!(br.status, 200);

    let spq_u = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_SPARQL,
            HttpVerb::Post,
            "refs",
            &[("ref", "wt1")],
            &[],
            &[],
            json!({ "update": "INSERT DATA { <https://example.org/lo#N1> <https://example.org/lo#status> \"alert\" }" }),
        ))
        .unwrap();
    assert_eq!(spq_u.status, 200, "{:?}", spq_u.body);

    let aw_br = plugin
        .handle(req_with(
            "mode_u",
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[("ref", "branch:wt1")],
            &[],
            json!({ "focus": ["https://example.org/lo#N1"] }),
        ))
        .unwrap();
    assert_eq!(aw_br.status, 200);
    assert_eq!(aw_br.body["meta"]["cache_hit"], false);

    let rev = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_REVERT,
            HttpVerb::Post,
            "refs",
            &[("ref", "wt1")],
            &[],
            &[],
            json!({}),
        ))
        .unwrap();
    assert_eq!(rev.status, 200);

    let del = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_DELETE,
            HttpVerb::Delete,
            "refs",
            &[("ref", "wt1")],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(del.status, 200);
    let gone = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "wt1")],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(gone.status, 404);

    // 配额限 2 个活跃 overlay，第 3 个返 429 + 短 TTL 到期清扫后返 409 ref_expired
    let q_put = plugin
        .handle(req_with(
            "mode_u",
            OP_ADMIN_QUOTA_PUT,
            HttpVerb::Put,
            "admin",
            &[],
            &[],
            &[],
            json!({ "max_active_overlays": 2, "default_overlay_ttl_ms": 15, "max_overlay_ttl_ms": 1000 }),
        ))
        .unwrap();
    assert_eq!(q_put.status, 200);
    assert_eq!(
        plugin
            .handle(req_with(
                "mode_u",
                OP_ADMIN_QUOTA_GET,
                HttpVerb::Get,
                "admin",
                &[],
                &[],
                &[],
                Value::Null
            ))
            .unwrap()
            .body["quota"]["max_active_overlays"],
        2
    );

    let o1 = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "overlay", "name": "ov1", "ttl_ms": 1000 }),
        ))
        .unwrap();
    let o2 = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "overlay", "name": "ov2", "ttl_ms": 15 }),
        ))
        .unwrap();
    assert_eq!(o1.status, 200);
    assert_eq!(o2.status, 200);

    let o3 = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "overlay", "name": "ov3", "ttl_ms": 1000 }),
        ))
        .unwrap();
    assert_eq!(o3.status, 429);
    assert_eq!(o3.body["error"]["code"], "QUOTA_EXCEEDED");

    std::thread::sleep(std::time::Duration::from_millis(30));
    let swept = plugin.sweep_expired_due(now_epoch_ms());
    assert!(swept >= 1, "expected ov2 swept by sweep_expired_due");

    let ov2_expired = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "overlay:ov2")],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(ov2_expired.status, 409);
    assert_eq!(ov2_expired.body["error"]["code"], "ref_expired");

    let o3_after = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "overlay", "name": "ov3", "ttl_ms": 1000 }),
        ))
        .unwrap();
    assert_eq!(o3_after.status, 200);

    // 5. Mode U canonical:reconcile 幂等重算与单调 Feed
    let rec1 = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_RECONCILE,
            HttpVerb::Post,
            "refs",
            &[],
            &[],
            &[],
            json!({ "cursor_watermark": 5, "mode": "truncate_and_recompute", "idempotency_key": "r-5" }),
        ))
        .unwrap();
    assert_eq!(rec1.status, 200, "{:?}", rec1.body);
    assert_eq!(rec1.body["idempotent_replay"], false);
    let rec_gen = rec1.body["reconciled_generation"].as_u64().unwrap();
    assert!(rec_gen > gen1);

    let rec_replay = plugin
        .handle(req_with(
            "mode_u",
            OP_REFS_RECONCILE,
            HttpVerb::Post,
            "refs",
            &[],
            &[],
            &[],
            json!({ "cursor_watermark": 5, "mode": "truncate_and_recompute", "idempotency_key": "r-5" }),
        ))
        .unwrap();
    assert_eq!(rec_replay.status, 200);
    assert_eq!(rec_replay.body["idempotent_replay"], true);

    let feed2 = plugin
        .handle(req_with(
            "mode_u",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("since", &gen1.to_string())],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert!(feed2.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event_kind"] == "cursor_reconciled"));

    // 6. Mode R 托管正典 /commit CAS + :merge/:promote + /admin/gc + 7 MCP 工具全连通
    let put_r = plugin
        .handle(req_with(
            "mode_r",
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[],
            &[("expected_epoch", "0")],
            &[],
            json!({ "payload": WIND_SCHEMA, "format": "turtle", "authority_mode": "rena" }),
        ))
        .unwrap();
    assert_eq!(put_r.status, 200);

    let no_cas = plugin
        .handle(req_with(
            "mode_r",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[],
            &[],
            json!({ "adds": [json_quad("https://example.org/lo#N2", "https://example.org/lo#status", "alert")] }),
        ))
        .unwrap();
    assert_eq!(no_cas.status, 428);

    let can_r = plugin
        .handle(req_with(
            "mode_r",
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    let gen_r = can_r.body["base_state_generation"].as_u64().unwrap();

    let ok_r_commit = plugin
        .handle(req_with(
            "mode_r",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[],
            &[("if-match", &format!("\"canonical:{gen_r}\""))],
            json!({ "adds": [json_quad("https://example.org/lo#N2", "https://example.org/lo#status", "alert")] }),
        ))
        .unwrap();
    assert_eq!(ok_r_commit.status, 200);
    let gen_r2 = ok_r_commit.body["state_generation"].as_u64().unwrap();

    let br_r = plugin
        .handle(req_with(
            "mode_r",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "branch", "name": "br_promote", "persistent": true, "adds": [json_quad("https://example.org/lo#N3", "https://example.org/lo#status", "stable")] }),
        ))
        .unwrap();
    assert_eq!(br_r.status, 200);
    let promoted = plugin
        .handle(req_with(
            "mode_r",
            OP_REFS_PROMOTE,
            HttpVerb::Post,
            "refs",
            &[("ref", "br_promote")],
            &[],
            &[],
            json!({ "cas": { "generation": gen_r2 } }),
        ))
        .unwrap();
    assert_eq!(promoted.status, 200);
    let merge_noop = plugin
        .handle(req_with(
            "mode_r",
            OP_REFS_MERGE,
            HttpVerb::Post,
            "refs",
            &[("ref", "br_promote")],
            &[],
            &[],
            json!({ "target_ref": "canonical", "cas": { "generation": promoted.body["state_generation"] } }),
        ))
        .unwrap();
    assert_eq!(merge_noop.status, 200);

    let refs_list = plugin
        .handle(req_with(
            "mode_r",
            OP_REFS_LIST,
            HttpVerb::Get,
            "refs",
            &[],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(refs_list.status, 200);
    let gc_resp = plugin
        .handle(req_with(
            "mode_r",
            OP_ADMIN_GC_POST,
            HttpVerb::Post,
            "admin",
            &[],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(gc_resp.status, 200);

    // MCP 7 个原语端到端检验
    assert_eq!(
        plugin
            .handle(mcp_req(
                "mode_u",
                OP_MCP_SCHEMA,
                json!({ "action": "get", "format": "turtle" })
            ))
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        plugin
            .handle(mcp_req(
                "mode_u",
                OP_MCP_AWAKEN,
                json!({ "focus": ["https://example.org/lo#N1"] })
            ))
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        plugin
            .handle(mcp_req(
                "mode_u",
                OP_MCP_RIPPLE,
                json!({ "candidates": [{ "id": "m1", "adds": [] }] })
            ))
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        plugin
            .handle(mcp_req("mode_r", OP_MCP_REFS, json!({ "action": "list" })))
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        plugin
            .handle(mcp_req("mode_u", OP_MCP_FEED, json!({ "since": 0 })))
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        plugin
            .handle(mcp_req(
                "mode_u",
                OP_MCP_RECONCILE,
                json!({ "cursor_watermark": 5 })
            ))
            .unwrap()
            .status,
        200
    );
    let can_r3 = plugin
        .handle(req_with(
            "mode_r",
            OP_REFS_GET,
            HttpVerb::Get,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    let mcp_c = plugin
        .handle(mcp_req("mode_r", OP_MCP_COMMIT, json!({ "cas": { "generation": can_r3.body["base_state_generation"] }, "adds": [json_quad("https://example.org/lo#N4", "https://example.org/lo#status", "alert")] })))
        .unwrap();
    assert_eq!(mcp_c.status, 200);
}

#[test]
fn wave35_feed_http_and_mcp_parity_256_plus_cursor_and_no_fake_slot_forced() {
    let mut datasets = HashMap::new();
    let ds_u = Arc::new(MemoryDataset::new(1));
    let ds_clamp = Arc::new(MemoryDataset::new(1));
    datasets.insert("mode_u".to_string(), Arc::clone(&ds_u));
    datasets.insert("clamp_u".to_string(), Arc::clone(&ds_clamp));
    let registry = Arc::new(DatasetRegistry::new(datasets, "mode_u", None));
    let plugin = LivingOntologyPlugin::try_from_registry(registry).expect("plugin boots");

    // 1. 校验 lo_feed MCP 工具 schema（limit maximum == 512 且包含 cursor）
    let lo_feed_tool = plugin
        .mcp_tools()
        .into_iter()
        .find(|t| t.spec.name == "lo_feed")
        .expect("lo_feed tool registered");
    assert_eq!(
        lo_feed_tool.spec.input_schema["properties"]["limit"]["maximum"],
        512
    );
    assert!(
        lo_feed_tool.spec.input_schema["properties"]
            .get("cursor")
            .is_some(),
        "lo_feed schema must expose cursor"
    );

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex:    <https://example.org/w35#> .

ex:fProp a owl:FunctionalProperty .
ex:Signal1 rdfs:subPropertyOf rmeta:signal .
"#;
    for ds_name in ["mode_u", "clamp_u"] {
        let put = plugin
            .handle(req_with(
                ds_name,
                OP_SCHEMA_PUT,
                HttpVerb::Put,
                "schema",
                &[],
                &[("expected_epoch", "0")],
                &[],
                json!({
                    "payload": schema_ttl,
                    "format": "turtle",
                    "authority_mode": "upstream",
                    "canonical_graphs": ["urn:g:facts"]
                }),
            ))
            .unwrap();
        assert_eq!(put.status, 200, "{:?}", put.body);
    }

    // 2. 向 mode_u 正典图直写双功能属性（无 rmeta:Open 槽）+ 260 个未知谓词 * 3
    let fact_g = NamedNode::new("urn:g:facts");
    {
        let mut tx = ds_u.begin_write().unwrap();
        for loc in [
            "https://example.org/w35#LocA",
            "https://example.org/w35#LocB",
        ] {
            tx.insert(&Quad {
                g: Some(fact_g.clone()),
                s: Term::NamedNode(NamedNode::new("https://example.org/w35#Hero")),
                p: NamedNode::new("https://example.org/w35#fProp"),
                o: Term::NamedNode(NamedNode::new(loc)),
            })
            .unwrap();
        }
        for i in 0..260u32 {
            let pred = NamedNode::new(format!("https://example.org/w35#wild_{i}"));
            for k in 0..3u32 {
                tx.insert(&Quad {
                    g: Some(fact_g.clone()),
                    s: Term::NamedNode(NamedNode::new(format!(
                        "https://example.org/w35#E_{i}_{k}"
                    ))),
                    p: pred.clone(),
                    o: Term::Literal(Literal {
                        lexical: format!("v_{k}"),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                })
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    // 2b. 向 clamp_u 写入 520 个未知谓词，校验 limit=1000 严格钳位为 512 且 has_more=true
    {
        let mut tx = ds_clamp.begin_write().unwrap();
        for i in 0..520u32 {
            let pred = NamedNode::new(format!("https://example.org/w35#cwild_{i}"));
            for k in 0..3u32 {
                tx.insert(&Quad {
                    g: Some(fact_g.clone()),
                    s: Term::NamedNode(NamedNode::new(format!(
                        "https://example.org/w35#C_{i}_{k}"
                    ))),
                    p: pred.clone(),
                    o: Term::Literal(Literal {
                        lexical: "c".into(),
                        datatype: None,
                        lang: None,
                        dir: None,
                    }),
                })
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let clamp_http = plugin
        .handle(req_with(
            "clamp_u",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("since", "0"), ("limit", "1000")],
            &[],
            Value::Null,
        ))
        .unwrap();
    assert_eq!(clamp_http.status, 200);
    assert_eq!(clamp_http.body["events"].as_array().unwrap().len(), 512);
    assert_eq!(clamp_http.body["has_more"], true);

    // 3. HTTP 与 MCP limit=50 完整游标分页对照
    let mut http_cursor: Option<String> = None;
    let mut mcp_cursor: Option<String> = None;
    let mut first_cursor: Option<String> = None;
    let mut http_events = Vec::new();
    let mut last_next_since;
    loop {
        let hq: Vec<(&str, &str)> = match &http_cursor {
            Some(c) => vec![("cursor", c.as_str()), ("limit", "50")],
            None => vec![("since", "0"), ("limit", "50")],
        };
        let mb = match &mcp_cursor {
            Some(c) => json!({ "cursor": c, "limit": 50 }),
            None => json!({ "since": 0, "limit": 50 }),
        };
        let hr = plugin
            .handle(req_with(
                "mode_u",
                OP_FEED_GET,
                HttpVerb::Get,
                "feed",
                &[],
                &hq,
                &[],
                Value::Null,
            ))
            .unwrap();
        let mr = plugin.handle(mcp_req("mode_u", OP_MCP_FEED, mb)).unwrap();
        assert_eq!(hr.status, 200);
        assert_eq!(mr.status, 200);
        assert_eq!(hr.body["resync_required"], false);
        assert_eq!(mr.body["resync_required"], false);
        assert_eq!(hr.body["latest_generation"], mr.body["latest_generation"]);
        assert_eq!(
            hr.body["page_last_generation"],
            mr.body["page_last_generation"]
        );
        assert_eq!(hr.body["next_since"], mr.body["next_since"]);
        assert_eq!(hr.body["has_more"], mr.body["has_more"]);

        let he = hr.body["events"].as_array().unwrap();
        let me = mr.body["events"].as_array().unwrap();
        assert_eq!(he.len(), me.len());
        for (hv, mv) in he.iter().zip(me.iter()) {
            assert_eq!(hv["generation"], mv["generation"]);
            assert_eq!(hv["event_kind"], mv["event_kind"]);
            assert_ne!(hv["event_kind"], "slot_forced");
        }
        if first_cursor.is_none() {
            first_cursor = hr.body["next_cursor"].as_str().map(ToString::to_string);
        }
        http_events.extend(he.iter().cloned());
        last_next_since = hr.body["next_since"].as_u64().unwrap();
        http_cursor = hr.body["next_cursor"].as_str().map(ToString::to_string);
        mcp_cursor = mr.body["next_cursor"].as_str().map(ToString::to_string);
        if hr.body["has_more"] == false {
            assert!(http_cursor.is_none() && mcp_cursor.is_none());
            break;
        }
    }
    assert!(http_events.len() >= 261, "got {} events", http_events.len());
    for pair in http_events.windows(2) {
        assert!(pair[1]["generation"].as_u64() > pair[0]["generation"].as_u64());
    }

    // 4. limit=1 HTTP 与 MCP 逐页游标校验
    let mut hc1: Option<String> = None;
    let mut mc1: Option<String> = None;
    let mut one_by_one_count = 0usize;
    loop {
        let hq: Vec<(&str, &str)> = match &hc1 {
            Some(c) => vec![("cursor", c.as_str()), ("limit", "1")],
            None => vec![("since", "0"), ("limit", "1")],
        };
        let mb = match &mc1 {
            Some(c) => json!({ "cursor": c, "limit": 1 }),
            None => json!({ "since": 0, "limit": 1 }),
        };
        let hr = plugin
            .handle(req_with(
                "mode_u",
                OP_FEED_GET,
                HttpVerb::Get,
                "feed",
                &[],
                &hq,
                &[],
                Value::Null,
            ))
            .unwrap();
        let mr = plugin.handle(mcp_req("mode_u", OP_MCP_FEED, mb)).unwrap();
        assert_eq!(hr.status, 200);
        assert_eq!(mr.status, 200);
        assert_eq!(hr.body["events"].as_array().unwrap().len(), 1);
        assert_eq!(mr.body["events"].as_array().unwrap().len(), 1);
        assert_eq!(hr.body["next_since"], mr.body["next_since"]);
        assert_ne!(hr.body["events"][0]["event_kind"], "slot_forced");
        one_by_one_count += 1;
        hc1 = hr.body["next_cursor"].as_str().map(ToString::to_string);
        mc1 = mr.body["next_cursor"].as_str().map(ToString::to_string);
        if hr.body["has_more"] == false {
            break;
        }
    }
    assert_eq!(one_by_one_count, http_events.len());

    // 5. 第二笔事务后，末页 next_since 必收到 canonical_updated，且重放旧 cursor 触发 snapshot_advanced
    {
        let mut tx = ds_u.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(fact_g),
            s: Term::NamedNode(NamedNode::new("https://example.org/w35#Hero")),
            p: NamedNode::new("https://example.org/w35#status"),
            o: Term::Literal(Literal {
                lexical: "alert".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let next_http = plugin
        .handle(req_with(
            "mode_u",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("since", &last_next_since.to_string()), ("limit", "50")],
            &[],
            Value::Null,
        ))
        .unwrap();
    let next_mcp = plugin
        .handle(mcp_req(
            "mode_u",
            OP_MCP_FEED,
            json!({ "since": last_next_since, "limit": 50 }),
        ))
        .unwrap();
    assert_eq!(next_http.status, 200);
    assert_eq!(next_mcp.status, 200);
    assert!(next_http.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event_kind"] == "canonical_updated"));
    assert!(next_mcp.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["event_kind"] == "canonical_updated"));

    let stale = first_cursor.expect("first cursor present");
    let stale_http = plugin
        .handle(req_with(
            "mode_u",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("cursor", &stale), ("limit", "50")],
            &[],
            Value::Null,
        ))
        .unwrap();
    let stale_mcp = plugin
        .handle(mcp_req(
            "mode_u",
            OP_MCP_FEED,
            json!({ "cursor": stale, "limit": 50 }),
        ))
        .unwrap();
    for resp in [stale_http, stale_mcp] {
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body["resync_required"], true);
        assert_eq!(resp.body["resync_reason"], "snapshot_advanced");
        assert!(resp.body["next_cursor"].is_null());
    }

    // 6. 非法 cursor 与类型错误 cursor
    let bad_http = plugin
        .handle(req_with(
            "mode_u",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("cursor", "bad-cursor")],
            &[],
            Value::Null,
        ))
        .unwrap();
    let bad_mcp = plugin
        .handle(mcp_req(
            "mode_u",
            OP_MCP_FEED,
            json!({ "cursor": "bad-cursor" }),
        ))
        .unwrap();
    assert_eq!(bad_http.status, 400);
    assert_eq!(bad_mcp.status, 400);

    let bad_type_mcp = plugin.handle(mcp_req("mode_u", OP_MCP_FEED, json!({ "cursor": 123 })));
    assert!(matches!(
        bad_type_mcp,
        Err(rena_plugin_spi::PluginError::BadRequest(_))
    ));
}

#[test]
fn wave35c_ripple_http_and_mcp_op3_budget_and_pareto_preferences() {
    let mut datasets = HashMap::new();
    let ds = Arc::new(MemoryDataset::new(1));
    datasets.insert("w35c".to_string(), Arc::clone(&ds));
    let registry = Arc::new(DatasetRegistry::new(datasets, "w35c", None));
    let plugin = LivingOntologyPlugin::try_from_registry(registry).expect("plugin boots");

    let schema = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/w35c_p#> .

ex:signalDim rdfs:subPropertyOf rmeta:signal .
ex:RiskSignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.7"^^xsd:decimal .
ex:AllySignal rdfs:subPropertyOf ex:signalDim ;
    rmeta:salience "0.5"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/w35c_p#>\n" .

ex:RiskRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?s ex:RiskSignal ?o } WHERE { ?s ex:alert ?o }" .

ex:AllyRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?s ex:AllySignal ?o } WHERE { ?s ex:assist ?o }" .

ex:DeriveSlotRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?s ex:slot \"derived_two\" } WHERE { ?s ex:triggerConflict \"yes\" }" .

ex:SlotShape a sh:NodeShape ;
    sh:targetNode ex:SlotNode ;
    rmeta:validFrom 1 ;
    sh:property ex:SlotProp .

ex:SlotProp a sh:PropertyShape ;
    sh:path ex:slot ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
    rmeta:validFrom 1 .
"#;

    let put = plugin
        .handle(req_with(
            "w35c",
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[],
            &[("expected_epoch", "0")],
            &[],
            json!({ "payload": schema, "format": "turtle", "authority_mode": "rena" }),
        ))
        .unwrap();
    assert_eq!(put.status, 200);

    let commit = plugin
        .handle(req_with(
            "w35c",
            OP_COMMIT_POST,
            HttpVerb::Post,
            "commit",
            &[],
            &[],
            &[("if-match", "1")],
            json!({
                "ref": "canonical",
                "adds": [
                    json_quad("https://example.org/w35c_p#SlotNode", "https://example.org/w35c_p#slot", "one"),
                    { "s": { "kind": "iri", "value": "https://example.org/w35c_p#Focus" }, "p": "https://example.org/w35c_p#link", "o": { "kind": "iri", "value": "https://example.org/w35c_p#B1" } },
                    { "s": { "kind": "iri", "value": "https://example.org/w35c_p#Focus" }, "p": "https://example.org/w35c_p#link", "o": { "kind": "iri", "value": "https://example.org/w35c_p#B2" } },
                    { "s": { "kind": "iri", "value": "https://example.org/w35c_p#B1" }, "p": "https://example.org/w35c_p#link", "o": { "kind": "iri", "value": "https://example.org/w35c_p#Goal" } },
                    { "s": { "kind": "iri", "value": "https://example.org/w35c_p#B2" }, "p": "https://example.org/w35c_p#link", "o": { "kind": "iri", "value": "https://example.org/w35c_p#Goal" } }
                ]
            }),
        ))
        .unwrap();
    assert_eq!(commit.status, 200, "{:?}", commit.body);

    let cands = json!([
        {
            "id": "bad_direct",
            "adds": [json_quad("https://example.org/w35c_p#SlotNode", "https://example.org/w35c_p#slot", "two")]
        },
        {
            "id": "bad_srl",
            "adds": [json_quad("https://example.org/w35c_p#SlotNode", "https://example.org/w35c_p#triggerConflict", "yes")]
        },
        {
            "id": "cand_mitigate",
            "adds": [json_quad("https://example.org/w35c_p#Memo", "https://example.org/w35c_p#note", "calm")]
        },
        {
            "id": "cand_mid",
            "adds": [json_quad("https://example.org/w35c_p#P1", "https://example.org/w35c_p#assist", "ally1")]
        },
        {
            "id": "cand_escalate",
            "adds": [
                json_quad("https://example.org/w35c_p#P1", "https://example.org/w35c_p#alert", "a1"),
                json_quad("https://example.org/w35c_p#P2", "https://example.org/w35c_p#alert", "a2")
            ]
        }
    ]);

    let make_body = |max_cap: usize, prefs: Option<Value>| {
        let mut obj = json!({
            "focus": ["https://example.org/w35c_p#Focus"],
            "target_anchors": ["https://example.org/w35c_p#Goal"],
            "cursor": 5,
            "budget": { "max_signals": max_cap, "max_dormant_nodes": max_cap, "max_bridges": max_cap },
            "candidates": cands
        });
        if let Some(p) = prefs {
            obj.as_object_mut().unwrap().insert("preferences".into(), p);
        }
        obj
    };
    let call_both = |body: Value| {
        let h = plugin
            .handle(req_with(
                "w35c",
                OP_RIPPLE_POST,
                HttpVerb::Post,
                "ripple",
                &[],
                &[],
                &[],
                body.clone(),
            ))
            .unwrap();
        let m = plugin.handle(mcp_req("w35c", OP_MCP_RIPPLE, body)).unwrap();
        assert_eq!(h.status, m.status);
        (h, m)
    };

    // 1. Unranked + budget={1,1,1} vs {64,64,64} HTTP/MCP parity
    let (h1, m1) = call_both(make_body(1, None));
    let (h64, m64) = call_both(make_body(64, None));
    for r in [&h1, &m1, &h64, &m64] {
        assert_eq!(r.status, 200, "{:?}", r.body);
        assert_eq!(r.body["pareto_mode"], "unranked_feasible");
        assert_eq!(
            r.body["excluded_infeasible_ids"],
            json!(["bad_direct", "bad_srl"])
        );
        assert_eq!(
            r.body["pareto_frontier"],
            json!(["cand_mitigate", "cand_mid", "cand_escalate"])
        );
        let esc = r.body["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "cand_escalate")
            .unwrap();
        assert_eq!(esc["added_signal_count"], 2);
        assert!(esc["dual_focus_bridge_count"].as_u64().unwrap() >= 2);
        assert!(esc["dormant_node_count"].as_u64().unwrap() >= 2);
    }
    assert_eq!(
        h1.body["candidates"][4]["facet_totals"],
        h64.body["candidates"][4]["facet_totals"]
    );
    assert_eq!(
        h1.body["candidates"][4]["cluster_id"],
        h64.body["candidates"][4]["cluster_id"]
    );

    // 2. Preferences: Minimize / Maximize / TargetBand / invalid 400
    let sig_dim = "https://example.org/w35c_p#signalDim";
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
        let (hr, mr) = call_both(make_body(64, Some(pref)));
        assert_eq!(hr.status, 200);
        assert_eq!(hr.body["pareto_mode"], "preference_guided");
        assert_eq!(hr.body["pareto_frontier"], expected);
        assert_eq!(mr.body["pareto_frontier"], expected);
    }

    let (bad_h, bad_m) = call_both(make_body(
        64,
        Some(
            json!({ "dimensions": { sig_dim: { "direction": "target_band", "min": 2.0, "max": 1.0 } } }),
        ),
    ));
    assert_eq!(bad_h.status, 400);
    assert_eq!(bad_m.status, 400);
}
