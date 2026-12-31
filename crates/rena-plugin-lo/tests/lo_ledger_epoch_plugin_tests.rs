// 覆盖:§causal-execution#RENA-CE-L2-05,RENA-CE-L2-06 & §dataset-service#RENA-DATASET-LO-LEDGER-01 (T-08, T-09)
//! `rena-plugin-lo` HTTP `/lo/ledger*`、`/lo/proposals/epoch*`、Oracle-Free RLS、H-5 门禁、`If-Match` 域隔离、严格 JSON 解析与 MCP 档案隔离测试。

use rena_plugin_lo::spec::{
    OP_ADMIN_MARKINGS_PUT, OP_COMMIT_POST, OP_LEDGER_GET, OP_LEDGER_RECEIPTS_POST,
    OP_LEDGER_RECEIPT_RECONCILE, OP_LEDGER_RECONCILE, OP_MCP_EPOCH_PROPOSAL, OP_MCP_LEDGER,
    OP_PROPOSALS_EPOCH_APPROVE, OP_PROPOSALS_EPOCH_GET, OP_PROPOSALS_EPOCH_HOLDOUT,
    OP_PROPOSALS_EPOCH_LIST, OP_PROPOSALS_EPOCH_POST, OP_PROPOSALS_EPOCH_REJECT, OP_SCHEMA_PUT,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, McpProfile, PluginCaller, PluginRequest,
    RequestTransport,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_NON_NEG_INT: &str = "http://www.w3.org/2001/XMLSchema#nonNegativeInteger";

fn caller_admin() -> PluginCaller {
    PluginCaller {
        authenticated: true,
        user: Some("admin".into()),
        tenant: Some("default".into()),
        principal_kind: CallerPrincipalKind::SystemAdmin,
        effective_mcp_profile: McpProfile::Admin,
        allow_markings: BTreeSet::new(),
        deny_markings: BTreeSet::new(),
        ..Default::default()
    }
}

fn caller_agent() -> PluginCaller {
    PluginCaller {
        authenticated: true,
        user: Some("agent_1".into()),
        tenant: Some("default".into()),
        principal_kind: CallerPrincipalKind::AutonomousAgent,
        effective_mcp_profile: McpProfile::Agent,
        allow_markings: BTreeSet::from(["DEPT_EAST".into()]),
        deny_markings: BTreeSet::new(),
        ..Default::default()
    }
}

fn caller_author() -> PluginCaller {
    PluginCaller {
        authenticated: true,
        user: Some("author_1".into()),
        tenant: Some("default".into()),
        principal_kind: CallerPrincipalKind::HumanAuthor,
        effective_mcp_profile: McpProfile::Author,
        allow_markings: BTreeSet::from(["DEPT_EAST".into()]),
        deny_markings: BTreeSet::new(),
        ..Default::default()
    }
}

fn req_with_transport(
    op_id: &str,
    resource: &str,
    transport: RequestTransport,
    caller: PluginCaller,
    body: Value,
    path_params: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
) -> PluginRequest {
    PluginRequest {
        group: "lo".into(),
        version: "v1".into(),
        resource: resource.into(),
        operation_id: op_id.into(),
        http_method: HttpVerb::Post,
        path: "/".into(),
        dataset: Some("default".into()),
        path_params,
        query_params: BTreeMap::new(),
        headers,
        body,
        caller,
        transport,
        request_id: Some("wp4-plugin-test".into()),
    }
}

fn req(
    op_id: &str,
    caller: PluginCaller,
    body: Value,
    path_params: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
) -> PluginRequest {
    let resource = if op_id.contains("ledger") {
        "ledger"
    } else if op_id.contains("proposals") || op_id.contains("epoch_proposal") {
        "proposals"
    } else if op_id.contains("markings") {
        "admin"
    } else if op_id.contains("commit") {
        "commit"
    } else {
        "schema"
    };
    let transport = if op_id.contains(".mcp.") {
        RequestTransport::Mcp
    } else {
        RequestTransport::Http
    };
    req_with_transport(
        op_id,
        resource,
        transport,
        caller,
        body,
        path_params,
        headers,
    )
}

const SCHEMA_V1: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RS a rmeta:RuleSet ; rmeta:prologue "PREFIX sc: <https://example.org/sc#>" .
sc:R1 a rmeta:Rule ; rmeta:inRuleSet sc:RS ; rmeta:validFrom 0 ; rmeta:srl "RULE { ?s sc:arr ?x } WHERE { ?s sc:nom ?x }" .
"#;

const PATCH_V2: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:R2 a rmeta:Rule ; rmeta:inRuleSet sc:RS ; rmeta:supersedes sc:R1 ; rmeta:validFrom 10 ; rmeta:srl "RULE { ?s sc:arr ?x } WHERE { ?s sc:cong ?x }" .
"#;

const PATCH_SECRET: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RSec a rmeta:Rule ; rmeta:inRuleSet sc:RS ; rmeta:validFrom 10 ; rmeta:srl "RULE { ?s sc:southSecret ?x } WHERE { ?s sc:cong ?x }" .
"#;

#[test]
fn plugin_ledger_epoch_http_rls_and_mcp_profiles() {
    let plugin = LivingOntologyPlugin::open_memory().expect("plugin");
    assert_eq!(plugin.resources().len(), 14);
    let tools = plugin.mcp_tools();
    assert_eq!(tools.len(), 14);

    // MCP 档案隔离：Agent 不可见写与 approve/reject
    let ledger_tool = tools.iter().find(|t| t.spec.name == "lo_ledger").unwrap();
    let ledger_agent_actions = ledger_tool.agent_spec.as_ref().unwrap().input_schema["properties"]
        ["action"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(ledger_agent_actions, &vec![json!("query")]);

    let prop_tool = tools
        .iter()
        .find(|t| t.spec.name == "lo_epoch_proposal")
        .unwrap();
    assert_eq!(
        prop_tool.action_min_profiles.get("approve"),
        Some(&McpProfile::Admin)
    );
    assert_eq!(
        prop_tool.action_min_profiles.get("reject"),
        Some(&McpProfile::Admin)
    );
    let prop_agent_actions = prop_tool.agent_spec.as_ref().unwrap().input_schema["properties"]
        ["action"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(prop_agent_actions, &vec![json!("list"), json!("get")]);

    // 发布初始 Schema Epoch 1
    let r_schema = plugin
        .handle(req(
            OP_SCHEMA_PUT,
            caller_admin(),
            json!({ "payload": SCHEMA_V1, "format": "turtle", "authority_mode": "rena" }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_schema.status, 200);

    // 写入真实业务事实，驱动零后门 OP2 反事实留出验证
    let mut adds = Vec::new();
    for (s, cur, cong) in [
        ("https://example.org/sc#T0", "1", "70"),
        ("https://example.org/sc#H1", "2", "71"),
        ("https://example.org/sc#H2", "2", "70"),
    ] {
        adds.push(json!({ "s": { "kind": "iri", "value": s }, "p": rena_lo_spi::RMETA_CURSOR, "o": { "kind": "literal", "lexical": cur, "datatype": XSD_NON_NEG_INT } }));
        adds.push(json!({ "s": { "kind": "iri", "value": s }, "p": "https://example.org/sc#nom", "o": { "kind": "literal", "lexical": "100", "datatype": XSD_INT } }));
        adds.push(json!({ "s": { "kind": "iri", "value": s }, "p": "https://example.org/sc#cong", "o": { "kind": "literal", "lexical": cong, "datatype": XSD_INT } }));
    }
    let r_commit = plugin
        .handle(req(
            OP_COMMIT_POST,
            caller_admin(),
            json!({ "ref": "canonical", "cas": { "generation": 1 }, "adds": adds }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_commit.status, 200, "{:?}", r_commit.body);

    // 开启 RLS 策略：DEPT_SOUTH 私有谓词
    let r_mk = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_PUT,
            caller_admin(),
            json!({
                "marking_policy_enabled": true,
                "rules": [{
                    "target": { "kind": "predicate", "predicate_iri": "https://example.org/sc#southSecret" },
                    "required_markings": ["DEPT_SOUTH"],
                    "denied_markings": []
                }]
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_mk.status, 200);

    // ablate 拒单 400
    let mut ablate_q = BTreeMap::new();
    ablate_q.insert("ablate".into(), "true".into());
    let r_ab = plugin
        .handle(PluginRequest {
            query_params: ablate_q,
            ..req(
                OP_LEDGER_RECEIPTS_POST,
                caller_author(),
                json!({}),
                BTreeMap::new(),
                BTreeMap::new(),
            )
        })
        .unwrap();
    assert_eq!(r_ab.status, 400);

    // 非豁免 AutonomousAgent HTTP 正典写被 H-5 拒绝 403
    let r_h5 = plugin
        .handle(req(
            OP_LEDGER_RECEIPTS_POST,
            caller_agent(),
            json!({ "receipt": { "receipt_id": "r_h5", "target_subject_iri": "https://example.org/sc#H1", "expectation": { "expectation_kind": "numeric_band_micros", "predicate_iri": "https://example.org/sc#arr", "target_micros": 100, "tolerance_micros": 5, "unit_iri": "u:p" }, "due_at_cursor": 2, "recorded_at_cursor": 1 } }),
            BTreeMap::new(),
            BTreeMap::from([("if-match".into(), "\"ledger:0\"".into())]),
        ))
        .unwrap();
    assert_eq!(r_h5.status, 403);

    // 跨域名 If-Match 与通配 '*' 返 400
    for bad_hdr in ["\"epoch:0\"", "*"] {
        let r_bad_etag = plugin
            .handle(req(
                OP_LEDGER_RECEIPTS_POST,
                caller_author(),
                json!({ "receipt": { "receipt_id": "r_pub", "target_subject_iri": "https://example.org/sc#H1", "expectation": { "expectation_kind": "numeric_band_micros", "predicate_iri": "https://example.org/sc#arr", "target_micros": 100, "tolerance_micros": 5, "unit_iri": "u:p" }, "due_at_cursor": 2, "recorded_at_cursor": 1 } }),
                BTreeMap::new(),
                BTreeMap::from([("if-match".into(), bad_hdr.into())]),
            ))
            .unwrap();
        assert_eq!(
            r_bad_etag.status, 400,
            "hdr={bad_hdr} body={:?}",
            r_bad_etag.body
        );
    }

    // 缺失 CAS -> 428
    let r_428 = plugin
        .handle(req(
            OP_LEDGER_RECEIPTS_POST,
            caller_author(),
            json!({ "receipt": { "receipt_id": "r_pub", "target_subject_iri": "https://example.org/sc#H1", "expectation": { "expectation_kind": "numeric_band_micros", "predicate_iri": "https://example.org/sc#arr", "target_micros": 100, "tolerance_micros": 5, "unit_iri": "u:p" }, "due_at_cursor": 2, "recorded_at_cursor": 1 } }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_428.status, 428);

    // 登记公开回执（Admin 登记南区保密回执）
    let mut g = 0u64;
    for (rid, subj, pred, caller) in [
        (
            "r_train",
            "https://example.org/sc#T0",
            "https://example.org/sc#arr",
            caller_author(),
        ),
        (
            "r_hold1",
            "https://example.org/sc#H1",
            "https://example.org/sc#arr",
            caller_author(),
        ),
        (
            "r_hold2",
            "https://example.org/sc#H2",
            "https://example.org/sc#arr",
            caller_author(),
        ),
        (
            "r_secret",
            "https://example.org/sc#S1",
            "https://example.org/sc#southSecret",
            caller_admin(),
        ),
    ] {
        let mut hdr = BTreeMap::new();
        hdr.insert("if-match".into(), format!("\"ledger:{g}\""));
        let res = plugin
            .handle(req(
                OP_LEDGER_RECEIPTS_POST,
                caller,
                json!({
                    "receipt": {
                        "receipt_id": rid,
                        "target_subject_iri": subj,
                        "expectation": { "expectation_kind": "numeric_band_micros", "predicate_iri": pred, "target_micros": 100, "tolerance_micros": 5, "unit_iri": "u:p" },
                        "due_at_cursor": 2,
                        "recorded_at_cursor": 2,
                        "closure_complete": true
                    }
                }),
                BTreeMap::new(),
                hdr,
            ))
            .unwrap();
        assert_eq!(res.status, 201, "failed for {rid}: {:?}", res.body);
        g = res.body["ledger_generation"].as_u64().unwrap();
    }

    // RLS 裁剪：DEPT_EAST 看不到 r_secret；直接 reconcile r_secret 返 Oracle-Free 404
    let r_get = plugin
        .handle(req(
            OP_LEDGER_GET,
            caller_agent(),
            json!({}),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_get.status, 200);
    let ids: Vec<&str> = r_get.body["receipts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["receipt_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    assert!(!ids.contains(&"r_secret"));

    let r_oracle = plugin
        .handle(req(
            OP_LEDGER_RECEIPT_RECONCILE,
            caller_author(),
            json!({
                "cas_ledger_generation": g,
                "observed_at_cursor": 2,
                "observed_value_micros": 70,
                "unit_iri": "u:wrong"
            }),
            BTreeMap::from([("id".into(), "r_secret".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(
        r_oracle.status, 404,
        "must return Oracle-Free 404, got {:?}",
        r_oracle.body
    );

    // 路径别名 /ledger/receipts/{id}:reconcile 与 body 冲突时返 400 receipt_id_mismatch
    let r_mismatch = plugin
        .handle(req(
            OP_LEDGER_RECEIPT_RECONCILE,
            caller_author(),
            json!({
                "receipt_id": "r_other",
                "cas_ledger_generation": g,
                "observed_at_cursor": 2,
                "observed_value_micros": 70,
                "unit_iri": "u:p"
            }),
            BTreeMap::from([("id".into(), "r_hold1".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_mismatch.status, 400);
    assert_eq!(r_mismatch.body["error"]["code"], "receipt_id_mismatch");

    // 对账公开回执
    let mut train_res_id = String::new();
    for (idx, rid) in ["r_train", "r_hold1", "r_hold2"].iter().enumerate() {
        let (op_id, pp) = if idx == 0 {
            (OP_LEDGER_RECONCILE, BTreeMap::new())
        } else {
            (
                OP_LEDGER_RECEIPT_RECONCILE,
                BTreeMap::from([("id".into(), (*rid).to_string())]),
            )
        };
        let rr = plugin
            .handle(req(
                op_id,
                caller_author(),
                json!({
                    "receipt_id": rid,
                    "cas_ledger_generation": g,
                    "observed_at_cursor": 2,
                    "observed_value_micros": 70,
                    "unit_iri": "u:p",
                    "note": "late"
                }),
                pp,
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(rr.status, 200, "{:?}", rr.body);
        g = rr.body["ledger_generation"].as_u64().unwrap();
        if idx == 0 {
            train_res_id = rr.body["residual_recorded"]["residual_id"]
                .as_str()
                .unwrap()
                .into();
        }
    }

    // Submit 涉及南区保密谓词的提案 -> 低权限 GET 返回 Oracle-Free 404
    let r_sec_prop = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_POST,
            caller_admin(),
            json!({
                "proposal_id": "prop_secret",
                "base_epoch": 1,
                "cas_ledger_generation": g,
                "valid_from_cursor": 10,
                "train_residual_ids": [train_res_id.clone()],
                "holdout_receipt_ids": ["r_hold1", "r_hold2"],
                "schema_delta_trig": PATCH_SECRET
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_sec_prop.status, 201, "{:?}", r_sec_prop.body);
    g = r_sec_prop.body["ledger_generation"].as_u64().unwrap();

    let r_hide = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_GET,
            caller_agent(),
            json!({}),
            BTreeMap::from([("id".into(), "prop_secret".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(
        r_hide.status, 404,
        "expected Oracle-Free 404 on secret proposal"
    );

    // 非法 ?status=bogus 返 400
    let mut bad_status_q = BTreeMap::new();
    bad_status_q.insert("status".into(), "bogus".into());
    let r_bad_st = plugin
        .handle(PluginRequest {
            query_params: bad_status_q,
            ..req(
                OP_PROPOSALS_EPOCH_LIST,
                caller_agent(),
                json!({}),
                BTreeMap::new(),
                BTreeMap::new(),
            )
        })
        .unwrap();
    assert_eq!(r_bad_st.status, 400);

    // Submit -> Malformed JSON (:validate-holdout / :reject) 返 400 -> 真实 OP2 Holdout -> Author Approve 403 -> Admin Approve 200
    let r_sub = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_POST,
            caller_author(),
            json!({
                "proposal_id": "prop_1",
                "base_epoch": 1,
                "cas_ledger_generation": g,
                "valid_from_cursor": 10,
                "train_residual_ids": [train_res_id],
                "holdout_receipt_ids": ["r_hold1", "r_hold2"],
                "schema_delta_trig": PATCH_V2
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_sub.status, 201, "{:?}", r_sub.body);
    let patch_sha = r_sub.body["patch_sha256"].as_str().unwrap().to_string();
    g = r_sub.body["ledger_generation"].as_u64().unwrap();

    let err_bad_val = plugin.handle(req(
        OP_PROPOSALS_EPOCH_HOLDOUT,
        caller_author(),
        json!({ "require_fiber_certification": "not_a_bool" }),
        BTreeMap::from([("id".into(), "prop_1".into())]),
        BTreeMap::new(),
    ));
    assert!(
        err_bad_val.is_err(),
        "malformed validate-holdout JSON must fail 400"
    );

    let err_bad_rej = plugin.handle(req(
        OP_PROPOSALS_EPOCH_REJECT,
        caller_admin(),
        json!({ "reason": 12345 }),
        BTreeMap::from([("id".into(), "prop_1".into())]),
        BTreeMap::new(),
    ));
    assert!(err_bad_rej.is_err(), "malformed reject JSON must fail 400");

    // 真实 OP2 反事实验证（零人工预测字段）
    let r_val = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_HOLDOUT,
            caller_author(),
            json!({ "cas_ledger_generation": g }),
            BTreeMap::from([("id".into(), "prop_1".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_val.status, 200, "{:?}", r_val.body);
    g = r_val.body["ledger_generation"].as_u64().unwrap();

    let r_deny = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_APPROVE,
            caller_author(),
            json!({ "expected_base_epoch": 1, "cas_ledger_generation": g, "expected_patch_sha256": patch_sha }),
            BTreeMap::from([("id".into(), "prop_1".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_deny.status, 403);

    let r_ok = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_APPROVE,
            caller_admin(),
            json!({ "expected_base_epoch": 1, "cas_ledger_generation": g, "expected_patch_sha256": patch_sha }),
            BTreeMap::from([("id".into(), "prop_1".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_ok.status, 200, "{:?}", r_ok.body);
    assert_eq!(r_ok.body["new_epoch"], 2);
    assert_eq!(r_ok.body["historical_epochs_mutated"], false);

    // MCP 分派与档案越权二次拦截（Agent 调写/approve 返 403）
    let mcp_list = plugin
        .handle(req(
            OP_MCP_EPOCH_PROPOSAL,
            caller_agent(),
            json!({ "action": "list" }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(mcp_list.status, 200);
    let mcp_ids: Vec<&str> = mcp_list.body["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["proposal_id"].as_str().unwrap())
        .collect();
    assert!(mcp_ids.contains(&"prop_1"));
    assert!(!mcp_ids.contains(&"prop_secret"));

    let mcp_deny_write = plugin
        .handle(req(
            OP_MCP_LEDGER,
            caller_agent(),
            json!({ "action": "record_receipt" }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(mcp_deny_write.status, 403);

    let mcp_deny_approve = plugin
        .handle(req(
            OP_MCP_EPOCH_PROPOSAL,
            caller_author(),
            json!({ "action": "approve", "proposal_id": "prop_1" }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(mcp_deny_approve.status, 403);

    let mcp_q = plugin
        .handle(req(
            OP_MCP_LEDGER,
            caller_agent(),
            json!({ "action": "query" }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(mcp_q.status, 200);

    let r_rej = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_REJECT,
            caller_admin(),
            json!({ "cas_ledger_generation": r_ok.body["ledger_generation"], "reason": "late" }),
            BTreeMap::from([("id".into(), "prop_1".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_rej.status, 409);
}

#[test]
fn plugin_r2_rls_entity_filter_and_count_side_channel() {
    let plugin = LivingOntologyPlugin::open_memory().expect("plugin");
    let r_schema = plugin
        .handle(req(
            OP_SCHEMA_PUT,
            caller_admin(),
            json!({ "payload": SCHEMA_V1, "format": "turtle", "authority_mode": "rena" }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_schema.status, 200);

    let r_mk = plugin
        .handle(req(
            OP_ADMIN_MARKINGS_PUT,
            caller_admin(),
            json!({
                "marking_policy_enabled": true,
                "rules": [
                    {
                        "target": { "kind": "predicate", "predicate_iri": "https://example.org/sc#southSecret" },
                        "required_markings": ["DEPT_SOUTH"],
                        "denied_markings": []
                    },
                    {
                        "target": { "kind": "entity", "entity_iri": "https://example.org/sc#southEntity" },
                        "required_markings": ["DEPT_SOUTH"],
                        "denied_markings": []
                    }
                ]
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_mk.status, 200);

    // 登记公开回执与残差
    let mut g = 0u64;
    for (rid, subj) in [
        ("r_t", "https://example.org/sc#T0"),
        ("r_h1", "https://example.org/sc#H1"),
        ("r_h2", "https://example.org/sc#H2"),
    ] {
        let res = plugin
            .handle(req(
                OP_LEDGER_RECEIPTS_POST,
                caller_author(),
                json!({
                    "receipt": {
                        "receipt_id": rid,
                        "target_subject_iri": subj,
                        "expectation": { "expectation_kind": "numeric_band_micros", "predicate_iri": "https://example.org/sc#arr", "target_micros": 100, "tolerance_micros": 5, "unit_iri": "u:p" },
                        "due_at_cursor": 2,
                        "recorded_at_cursor": 2,
                        "closure_complete": true
                    }
                }),
                BTreeMap::new(),
                BTreeMap::from([("if-match".into(), format!("\"ledger:{g}\""))]),
            ))
            .unwrap();
        assert_eq!(res.status, 201, "{:?}", res.body);
        g = res.body["ledger_generation"].as_u64().unwrap();
    }
    let rr = plugin
        .handle(req(
            OP_LEDGER_RECONCILE,
            caller_author(),
            json!({
                "receipt_id": "r_t",
                "cas_ledger_generation": g,
                "observed_at_cursor": 2,
                "observed_value_micros": 70,
                "unit_iri": "u:p"
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(rr.status, 200, "{:?}", rr.body);
    g = rr.body["ledger_generation"].as_u64().unwrap();
    let train_res_id = rr.body["residual_recorded"]["residual_id"]
        .as_str()
        .unwrap()
        .to_string();

    // R2-P1-5: 开启 RLS 时，管理员写入涉密回执前后，低权限 Agent 看到的 mechanism_count / verified_fact_count 必须完全一致
    let before = plugin
        .handle(req(
            OP_LEDGER_GET,
            caller_agent(),
            json!({}),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(before.status, 200);
    let r_sec = plugin
        .handle(req(
            OP_LEDGER_RECEIPTS_POST,
            caller_admin(),
            json!({
                "receipt": {
                    "receipt_id": "r_sec_cnt",
                    "target_subject_iri": "https://example.org/sc#S2",
                    "mechanism_id": "M_secret_only",
                    "expectation": { "expectation_kind": "numeric_band_micros", "predicate_iri": "https://example.org/sc#southSecret", "target_micros": 100, "tolerance_micros": 5, "unit_iri": "u:p" },
                    "due_at_cursor": 2,
                    "recorded_at_cursor": 2,
                    "closure_complete": true
                }
            }),
            BTreeMap::new(),
            BTreeMap::from([("if-match".into(), format!("\"ledger:{g}\""))]),
        ))
        .unwrap();
    assert_eq!(r_sec.status, 201, "{:?}", r_sec.body);
    g = r_sec.body["ledger_generation"].as_u64().unwrap();
    let after = plugin
        .handle(req(
            OP_LEDGER_GET,
            caller_agent(),
            json!({}),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(after.status, 200);
    assert_eq!(
        before.body["mechanism_count"], after.body["mechanism_count"],
        "RLS must not leak secret mechanism_count"
    );
    assert_eq!(
        before.body["verified_fact_count"], after.body["verified_fact_count"],
        "RLS must not leak secret verified_fact_count"
    );

    // R2-P1-4: SRL RULE 引用受保护 Entity IRI 与 FILTER 引用受保护谓词
    let patch_entity = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:REnt a rmeta:Rule ; rmeta:inRuleSet sc:RS ; rmeta:validFrom 10 ; rmeta:srl "RULE { ?s sc:arr ?x } WHERE { ?s sc:nom ?x . FILTER(?s != sc:southEntity) }" .
"#;
    let patch_filter_pred = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix sc:    <https://example.org/sc#> .
sc:RFlt a rmeta:Rule ; rmeta:inRuleSet sc:RS ; rmeta:validFrom 10 ; rmeta:srl "RULE { ?s sc:arr ?x } WHERE { ?s sc:nom ?x . FILTER(?x != sc:southSecret) }" .
"#;
    for (pid, patch) in [("p_ent_lo", patch_entity), ("p_flt_lo", patch_filter_pred)] {
        let r_deny = plugin
            .handle(req(
                OP_PROPOSALS_EPOCH_POST,
                caller_author(),
                json!({
                    "proposal_id": pid,
                    "base_epoch": 1,
                    "cas_ledger_generation": g,
                    "valid_from_cursor": 10,
                    "train_residual_ids": [train_res_id],
                    "holdout_receipt_ids": ["r_h1", "r_h2"],
                    "schema_delta_trig": patch
                }),
                BTreeMap::new(),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(
            r_deny.status, 403,
            "low-priv submit {pid} must return 403, got {:?}",
            r_deny.body
        );
    }

    let r_adm = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_POST,
            caller_admin(),
            json!({
                "proposal_id": "p_ent_adm",
                "base_epoch": 1,
                "cas_ledger_generation": g,
                "valid_from_cursor": 10,
                "train_residual_ids": [train_res_id],
                "holdout_receipt_ids": ["r_h1", "r_h2"],
                "schema_delta_trig": patch_entity
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_adm.status, 201, "{:?}", r_adm.body);
    let derived_caps = r_adm.body["proposal"]["capability_reqs"]
        .as_array()
        .unwrap();
    assert!(
        derived_caps
            .iter()
            .any(|c| c["delta_id"] == "server_derived_rls_scopes"
                && c["touched_security_scopes"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!("DEPT_SOUTH")))),
        "admin submit must persist server_derived_rls_scopes with DEPT_SOUTH: {derived_caps:?}"
    );
    g = r_adm.body["ledger_generation"].as_u64().unwrap();

    let r_get_hide = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_GET,
            caller_agent(),
            json!({}),
            BTreeMap::from([("id".into(), "p_ent_adm".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_get_hide.status, 404);

    let mut restricted_admin = caller_admin();
    restricted_admin.deny_markings.insert("DEPT_SOUTH".into());
    let r_rej_hide = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_REJECT,
            restricted_admin,
            json!({ "cas_ledger_generation": g, "reason": "probe" }),
            BTreeMap::from([("id".into(), "p_ent_adm".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(
        r_rej_hide.status, 404,
        "restricted SystemAdmin with deny_markings must receive Oracle-Free 404 on :reject, got {:?}",
        r_rej_hide.body
    );

    let r_flt_adm = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_POST,
            caller_admin(),
            json!({
                "proposal_id": "p_flt_adm",
                "base_epoch": 1,
                "cas_ledger_generation": g,
                "valid_from_cursor": 10,
                "train_residual_ids": [train_res_id],
                "holdout_receipt_ids": ["r_h1", "r_h2"],
                "schema_delta_trig": patch_filter_pred
            }),
            BTreeMap::new(),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_flt_adm.status, 201, "{:?}", r_flt_adm.body);
    let flt_caps = r_flt_adm.body["proposal"]["capability_reqs"]
        .as_array()
        .unwrap();
    assert!(
        flt_caps.iter().any(|c| c["delta_id"] == "server_derived_rls_scopes"
            && c["touched_security_scopes"]
                .as_array()
                .is_some_and(|a| a.contains(&json!("DEPT_SOUTH")))),
        "admin submit patch_filter_pred must persist server_derived_rls_scopes with DEPT_SOUTH: {flt_caps:?}"
    );
    let r_flt_hide = plugin
        .handle(req(
            OP_PROPOSALS_EPOCH_GET,
            caller_agent(),
            json!({}),
            BTreeMap::from([("id".into(), "p_flt_adm".into())]),
            BTreeMap::new(),
        ))
        .unwrap();
    assert_eq!(r_flt_hide.status, 404);
}
