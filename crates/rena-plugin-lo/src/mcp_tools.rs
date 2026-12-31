//! Living Ontology v2 解耦的 14 个结构化 `/mcp` 原语绑定声明。

use crate::spec::{
    OP_MCP_ADMIN_MARKINGS, OP_MCP_AWAKEN, OP_MCP_BOTTLENECK, OP_MCP_COMMIT, OP_MCP_EPOCH_PROPOSAL,
    OP_MCP_EVOLVE, OP_MCP_EXPLORER_SIMULATE, OP_MCP_FEED, OP_MCP_LEDGER, OP_MCP_RECONCILE,
    OP_MCP_REFS, OP_MCP_RIPPLE, OP_MCP_SCHEMA, OP_MCP_VERIFY,
};
use rena_plugin_spi::{ApiOp, McpProfile, McpToolBinding, McpToolSpec, ResourceScope};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn op_map(entries: &[(&str, ApiOp)]) -> BTreeMap<String, ApiOp> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_string(), *v))
        .collect()
}

fn profile_map(entries: &[(&str, McpProfile)]) -> BTreeMap<String, McpProfile> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_string(), *v))
        .collect()
}

fn spec(name: &str, description: &str, input_schema: Value) -> McpToolSpec {
    McpToolSpec {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
    }
}

fn simple_tool(
    op_id: &str,
    resource: &str,
    default_op: ApiOp,
    min_profile: McpProfile,
    name: &str,
    description: &str,
    input_schema: Value,
) -> McpToolBinding {
    McpToolBinding {
        operation_id: op_id.into(),
        resource: resource.into(),
        scope: ResourceScope::Both,
        default_op,
        action_ops: BTreeMap::new(),
        min_profile,
        action_min_profiles: BTreeMap::new(),
        default_action: None,
        spec: spec(name, description, input_schema),
        agent_spec: None,
    }
}

pub fn lo_mcp_tools() -> Vec<McpToolBinding> {
    vec![
        McpToolBinding {
            operation_id: OP_MCP_SCHEMA.into(),
            resource: "schema".into(),
            scope: ResourceScope::Both,
            default_op: ApiOp::Read,
            action_ops: op_map(&[("get", ApiOp::Read), ("put", ApiOp::Admin), ("patch", ApiOp::Admin)]),
            min_profile: McpProfile::Agent,
            action_min_profiles: profile_map(&[("put", McpProfile::Author), ("patch", McpProfile::Author)]),
            default_action: Some("get".into()),
            spec: spec(
                "lo_schema",
                "Inspect or publish immutable Living Ontology v2 RDF 1.2 schema epochs",
                json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["get", "put", "patch"] },
                        "dataset": { "type": "string" },
                        "format": { "type": "string", "enum": ["trig", "turtle", "yamlld", "jsonld", "toon"] },
                        "epoch": { "type": "integer", "minimum": 0 },
                        "expected_epoch": { "type": "integer", "minimum": 0 },
                        "payload": { "type": "string" },
                        "authority_mode": { "type": "string", "enum": ["upstream", "rena"] },
                        "canonical_graphs": { "type": "array", "items": { "type": "string" } }
                    }
                }),
            ),
            agent_spec: Some(spec(
                "lo_schema",
                "Inspect the active Living Ontology v2 schema epoch (read-only)",
                json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["get"] },
                        "dataset": { "type": "string" },
                        "format": { "type": "string", "enum": ["trig", "turtle", "yamlld", "jsonld", "toon"] },
                        "epoch": { "type": "integer", "minimum": 0 }
                    }
                }),
            )),
        },
        simple_tool(
            OP_MCP_AWAKEN,
            "awaken",
            ApiOp::Read,
            McpProfile::Agent,
            "lo_awaken",
            "Evaluate blindfolded epistemic views, SRL rules, signals, convergences, and PPR bridges on any ref",
            json!({
                "type": "object",
                "properties": {
                    "dataset": { "type": "string" }, "ref": {},
                    "focus": { "type": "array", "items": { "type": "string" } },
                    "target_anchors": { "type": "array", "items": { "type": "string" } },
                    "perspectives": { "type": "array", "items": { "type": "string" } },
                    "cursor": { "type": "integer", "minimum": 0 }, "budget": { "type": "object" },
                    "staleness_weight": { "type": "number", "minimum": 0.0, "maximum": 4.0 },
                    "staleness_window_cursors": { "type": "integer", "minimum": 1 },
                    "facets": { "type": "object" }, "rank_by": { "type": "string" },
                    "factored_hypotheses": { "type": "array", "items": { "type": "object" } },
                    "include_open_facts": { "type": "boolean" }, "caller_scope_actor": { "type": "string" }
                }
            }),
        ),
        simple_tool(
            OP_MCP_RIPPLE,
            "ripple",
            ApiOp::Read,
            McpProfile::Agent,
            "lo_ripple",
            "Run OP6 isolated CoW wind-tunnel delta rehearsal over 1..=8 candidates without mutating canonical",
            json!({
                "type": "object",
                "properties": {
                    "dataset": { "type": "string" }, "ref": {},
                    "focus": { "type": "array", "items": { "type": "string" } },
                    "target_anchors": { "type": "array", "items": { "type": "string" } },
                    "perspectives": { "type": "array", "items": { "type": "string" } },
                    "cursor": { "type": "integer", "minimum": 0 }, "caller_scope_actor": { "type": "string" },
                    "rank_by": { "type": "string" }, "budget": { "type": "object" },
                    "preferences": { "type": "object" }, "verification": { "type": "object" },
                    "factored_hypotheses": { "type": "array", "items": { "type": "object" } },
                    "candidates": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["candidates"]
            }),
        ),
        McpToolBinding {
            operation_id: OP_MCP_REFS.into(),
            resource: "refs".into(),
            scope: ResourceScope::Both,
            default_op: ApiOp::Read,
            action_ops: op_map(&[
                ("list", ApiOp::Read), ("get", ApiOp::Read), ("query", ApiOp::Read),
                ("fork", ApiOp::Write), ("delete", ApiOp::Write), ("merge", ApiOp::Write),
                ("revert", ApiOp::Write), ("promote", ApiOp::Write), ("sparql", ApiOp::Write),
            ]),
            min_profile: McpProfile::Agent,
            action_min_profiles: profile_map(&[
                ("delete", McpProfile::Author), ("merge", McpProfile::Author),
                ("revert", McpProfile::Author), ("promote", McpProfile::Author),
                ("sparql", McpProfile::Author),
            ]),
            default_action: Some("list".into()),
            spec: spec(
                "lo_refs",
                "Manage canonical, CoW branch, and TTL overlay refs (:fork, :merge, :revert, :promote, /sparql)",
                json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "get", "query", "fork", "delete", "merge", "revert", "promote", "sparql"] },
                        "dataset": { "type": "string" },
                        "ref": { "type": "string" },
                        "query": { "type": "string" },
                        "kind": { "type": "string", "enum": ["overlay", "branch"] },
                        "name": { "type": "string" },
                        "ttl_ms": { "type": "integer", "minimum": 1 },
                        "persistent": { "type": "boolean" },
                        "target_ref": { "type": "string" },
                        "update": { "type": "string" },
                        "cas": { "type": "object" },
                        "adds": { "type": "array", "items": { "type": "object" } },
                        "deletes": { "type": "array", "items": { "type": "object" } }
                    }
                }),
            ),
            agent_spec: None,
        },
        simple_tool(
            OP_MCP_COMMIT,
            "commit",
            ApiOp::Write,
            McpProfile::Author,
            "lo_commit",
            "Commit RDF delta or SPARQL Update onto an overlay, branch, or Mode R canonical (CAS guarded)",
            json!({
                "type": "object",
                "properties": {
                    "dataset": { "type": "string" }, "ref": {}, "cas": { "type": "object" },
                    "expected_generation": { "type": "integer", "minimum": 0 },
                    "adds": { "type": "array", "items": { "type": "object" } },
                    "deletes": { "type": "array", "items": { "type": "object" } },
                    "adds_rdf": { "type": "string" }, "deletes_rdf": { "type": "string" },
                    "sparql_update": { "type": "string" },
                    "reclassify_assertions_to_belief": { "type": "array", "items": { "type": "object" } }
                }
            }),
        ),
        simple_tool(
            OP_MCP_RECONCILE,
            "refs",
            ApiOp::Write,
            McpProfile::Author,
            "lo_reconcile",
            "Idempotently reconcile open lifecycle state back to cursor_watermark under Mode U",
            json!({
                "type": "object",
                "properties": {
                    "dataset": { "type": "string" },
                    "cursor_watermark": { "type": "integer", "minimum": 0 },
                    "mode": { "type": "string", "enum": ["truncate_and_recompute"] },
                    "idempotency_key": { "type": "string" }
                },
                "required": ["cursor_watermark"]
            }),
        ),
        simple_tool(
            OP_MCP_FEED,
            "feed",
            ApiOp::Read,
            McpProfile::Agent,
            "lo_feed",
            "Poll strictly monotonic Living Ontology change feed (?since=<gen>) including upstream SPARQL updates",
            json!({
                "type": "object",
                "properties": {
                    "dataset": { "type": "string" },
                    "since": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 512 },
                    "cursor": { "type": "string", "description": "Opaque pagination cursor returned as next_cursor" }
                }
            }),
        ),
        simple_tool(
            OP_MCP_ADMIN_MARKINGS,
            "admin",
            ApiOp::Admin,
            McpProfile::Admin,
            "lo_admin_markings",
            "Admin-only Mandatory Marking RLS policy management (get/put/patch with If-Match CAS)",
            json!({ "type": "object", "properties": { "dataset": { "type": "string" }, "action": { "type": "string", "enum": ["get", "put", "patch"] }, "marking_policy_enabled": { "type": "boolean" }, "rules": { "type": "array" }, "upserts": { "type": "array" }, "removals": { "type": "array" }, "expected_generation": { "type": "integer", "minimum": 0 } } }),
        ),
        McpToolBinding {
            operation_id: OP_MCP_EVOLVE.into(),
            resource: "evolve".into(),
            scope: ResourceScope::Both,
            default_op: ApiOp::Read,
            action_ops: op_map(&[
                ("list_solvers", ApiOp::Read),
                ("dry_run", ApiOp::Read),
                ("commit", ApiOp::Write),
            ]),
            min_profile: McpProfile::Agent,
            action_min_profiles: BTreeMap::new(),
            default_action: Some("dry_run".into()),
            spec: spec(
                "lo_evolve",
                "Discover deterministic solvers or advance unified hybrid (discrete + ODE) evolution on a ref",
                json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list_solvers", "dry_run", "commit"] },
                        "dataset": { "type": "string" },
                        "ref": {},
                        "horizon": { "type": "object" },
                        "schedule_events": { "type": "array", "items": { "type": "object" } },
                        "initial_adds": { "type": "array", "items": { "type": "object" } },
                        "initial_deletes": { "type": "array", "items": { "type": "object" } },
                        "cas": { "type": "object" },
                        "idempotency_key": { "type": "string" }
                    }
                }),
            ),
            agent_spec: None,
        },
        simple_tool(
            OP_MCP_BOTTLENECK,
            "bottleneck",
            ApiOp::Read,
            McpProfile::Agent,
            "lo_bottleneck",
            "Extract deterministic QuickXplain MUS, AND-OR dominator cut, and 5-way BOUNDED_UNSAT diagnosis under RLS pre-projection",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["extract_cut"] },
                    "dataset": { "type": "string" },
                    "ref": {},
                    "goal_expr": { "type": "string" },
                    "candidate_constraints": { "type": "array", "items": { "type": "object" } },
                    "budget": { "type": "object" },
                    "horizon_ticks": { "type": "integer", "minimum": 0 },
                    "horizon_is_business_deadline": { "type": "boolean" },
                    "inductive_invariant": { "type": "object" }
                },
                "required": ["goal_expr"],
                "additionalProperties": false
            }),
        ),
        simple_tool(
            OP_MCP_EXPLORER_SIMULATE,
            "explorer",
            ApiOp::Read,
            McpProfile::Agent,
            "lo_explorer_simulate",
            "Dry-run a rena-explorer/1 proposal in a read-only CoW overlay through five firewall gates (Zero Direct Commit)",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["simulate_proposal"] },
                    "dataset": { "type": "string" },
                    "protocol": { "type": "string" },
                    "proposal_id": { "type": "string" },
                    "source_packet_id": { "type": "string" },
                    "target_ref": {},
                    "base_cursor": { "type": "integer", "minimum": 0 },
                    "base_epoch": { "type": "integer", "minimum": 0 },
                    "change_slot": { "type": "string", "enum": ["D0", "D1", "D2_evid", "D2_trans", "D3"] },
                    "adds": { "type": "array", "items": { "type": "object" } },
                    "deletes": { "type": "array", "items": { "type": "object" } },
                    "candidate_schema_patch_trig": { "type": "string" },
                    "goal_expr": { "type": "string" },
                    "reencoded_goal_expr": { "type": "string" },
                    "inductive_invariant": { "type": "object" },
                    "distinguishing_expectations": { "type": "array", "items": { "type": "string" } },
                    "competing_explanations": { "type": "array", "items": { "type": "string" } },
                    "pending_checks": { "type": "array", "items": { "type": "string" } },
                    "verification_spec": { "type": "object" },
                    "effective_cursor": { "type": "integer", "minimum": 0 }
                },
                "required": ["protocol", "proposal_id", "target_ref", "base_cursor", "base_epoch", "change_slot", "effective_cursor"],
                "additionalProperties": false
            }),
        ),
        McpToolBinding {
            operation_id: OP_MCP_LEDGER.into(),
            resource: "ledger".into(),
            scope: ResourceScope::Both,
            default_op: ApiOp::Read,
            action_ops: op_map(&[
                ("query", ApiOp::Read),
                ("record_receipt", ApiOp::Write),
                ("reconcile", ApiOp::Write),
            ]),
            min_profile: McpProfile::Agent,
            action_min_profiles: profile_map(&[
                ("record_receipt", McpProfile::Author),
                ("reconcile", McpProfile::Author),
            ]),
            default_action: Some("query".into()),
            spec: spec(
                "lo_ledger",
                "Query, record prediction receipts, or reconcile observations against urn:rena:lo:ledger",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": { "type": "string", "enum": ["query", "record_receipt", "reconcile"] },
                        "dataset": { "type": "string" },
                        "ref": { "type": "string" },
                        "include_receipts": { "type": "boolean" },
                        "include_residuals": { "type": "boolean" },
                        "cas_ledger_generation": { "type": "integer", "minimum": 0 },
                        "receipt": { "type": "object" },
                        "receipt_id": { "type": "string" },
                        "observed_at_cursor": { "type": "integer", "minimum": 0 },
                        "observed_value_micros": { "type": ["integer", "string"] },
                        "observed_term": { "type": "object" },
                        "unit_iri": { "type": "string" },
                        "candidate_mechanism_ids": { "type": "array", "items": { "type": "string" } },
                        "observation_anomaly": { "type": "boolean" },
                        "note": { "type": "string" }
                    }
                }),
            ),
            agent_spec: Some(spec(
                "lo_ledger",
                "Query RLS-filtered persistent prediction receipts and competing residuals (read-only)",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": { "type": "string", "enum": ["query"] },
                        "dataset": { "type": "string" },
                        "ref": { "type": "string" },
                        "include_receipts": { "type": "boolean" },
                        "include_residuals": { "type": "boolean" }
                    }
                }),
            )),
        },
        McpToolBinding {
            operation_id: OP_MCP_EPOCH_PROPOSAL.into(),
            resource: "proposals".into(),
            scope: ResourceScope::Both,
            default_op: ApiOp::Read,
            action_ops: op_map(&[
                ("list", ApiOp::Read),
                ("get", ApiOp::Read),
                ("submit", ApiOp::Write),
                ("validate_holdout", ApiOp::Write),
                ("approve", ApiOp::Admin),
                ("reject", ApiOp::Admin),
            ]),
            min_profile: McpProfile::Agent,
            action_min_profiles: profile_map(&[
                ("submit", McpProfile::Author),
                ("validate_holdout", McpProfile::Author),
                ("approve", McpProfile::Admin),
                ("reject", McpProfile::Admin),
            ]),
            default_action: Some("list".into()),
            spec: spec(
                "lo_epoch_proposal",
                "List, submit, validate holdout, approve, or reject EpochChangeProposal items (approve/reject Admin-only)",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "get", "submit", "validate_holdout", "approve", "reject"] },
                        "dataset": { "type": "string" },
                        "status": { "type": "string" },
                        "proposal_id": { "type": "string" },
                        "base_epoch": { "type": "integer", "minimum": 0 },
                        "expected_base_epoch": { "type": "integer", "minimum": 0 },
                        "cas_ledger_generation": { "type": "integer", "minimum": 0 },
                        "expected_patch_sha256": { "type": "string" },
                        "valid_from_cursor": { "type": "integer", "minimum": 0 },
                        "train_residual_ids": { "type": "array", "items": { "type": "string" } },
                        "holdout_receipt_ids": { "type": "array", "items": { "type": "string" } },
                        "competing_mechanism_iris": { "type": "array", "items": { "type": "string" } },
                        "schema_delta_trig": { "type": "string" },
                        "capability_reqs": { "type": "array", "items": { "type": "object" } },
                        "require_fiber_certification": { "type": "boolean" },
                        "fiber_check_json": { "type": "object" },
                        "reason": { "type": "string" }
                    }
                }),
            ),
            agent_spec: Some(spec(
                "lo_epoch_proposal",
                "List or inspect EpochChangeProposal items (read-only)",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "get"] },
                        "dataset": { "type": "string" },
                        "status": { "type": "string" },
                        "proposal_id": { "type": "string" }
                    }
                }),
            )),
        },
        simple_tool(
            OP_MCP_VERIFY,
            "verify",
            ApiOp::Read,
            McpProfile::Agent,
            "lo_verify",
            "Run stateless deterministic CEVS-Lite checks (anti_self_licensing, pass2_refutation, discrete_transition, opponent_witness)",
            json!({
                "type": "object",
                "properties": {
                    "dataset": { "type": "string" },
                    "action": { "type": "string", "enum": ["anti_self_licensing", "pass2_refutation", "discrete_transition", "opponent_witness"] },
                    "proposal": { "type": "object" },
                    "protected": { "type": "object" },
                    "dependency_graph": { "type": "object" },
                    "fiber_certification": { "type": "object" },
                    "spans": { "type": "array", "items": { "type": "object" } },
                    "request": { "type": "object" },
                    "frozen_set": { "type": "object" },
                    "strategy": { "type": "object" },
                    "assumption_tags": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["action"]
            }),
        ),
    ]
}
